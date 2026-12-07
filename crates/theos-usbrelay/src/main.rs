//! theos-usbrelay: sits between QEMU's usb-redir socket and `usbredirect`,
//! filtering the Super+Escape pause chord, and follows the physical USB port
//! across re-enumeration (keyboard bootloader, new PID).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use theos_usbrelay::desc::DescStore;
use theos_usbrelay::hid::KbdLayout;
use theos_usbrelay::hooks::BusHooks;
use theos_usbrelay::port::{self, UsbDev};
use theos_usbrelay::inject::{bind_control, serve_control, Driver, Rng};
use theos_usbrelay::relay::{relay_inject, Extra, Inject};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::mpsc;
use tokio::net::{TcpListener, UnixListener};
use tokio::process::{Child, Command};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// sysfs port name, e.g. 1-2
    #[arg(long, global = true, default_value = "")]
    port: String,
    /// Unix socket QEMU connects to (chardev socket, reconnect=1)
    #[arg(long)]
    listen: Option<PathBuf>,
    /// usbredirect binary
    #[arg(long, env = "THEOS_USBREDIRECT", default_value = "usbredirect")]
    usbredirect: String,
    /// sysfs root (tests)
    #[arg(long, global = true, default_value = port::SYSFS, hide = true)]
    sysfs: PathBuf,
    /// Where report descriptors are persisted (<state-dir>/<vid>-<pid>/<ep>.bin)
    #[arg(long, default_value = "/var/lib/theos/usbrelay")]
    state_dir: PathBuf,
    /// Control socket for Claude's injected input (JSON lines); without it nothing is injected
    #[arg(long)]
    control: Option<PathBuf>,
    /// Group that may use the control socket (it is made mode 0660 and chowned to it)
    #[arg(long)]
    control_group: Option<String>,
    /// Seed for the keystroke timing jitter (tests); default: from the clock
    #[arg(long, hide = true)]
    seed: Option<u64>,
    #[command(subcommand)]
    cmd: Option<Sub>,
}

/// Where the control socket's commands go: the current VM session, if any.
type Slot = Arc<StdMutex<Option<mpsc::Sender<Inject>>>>;
type Cancel = Arc<tokio::sync::watch::Sender<u64>>;

#[derive(Subcommand)]
enum Sub {
    /// Re-probe the port's interfaces so the kernel HID driver rebinds (ExecStopPost).
    Release,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    anyhow::ensure!(!cli.port.is_empty(), "--port is required");
    if let Some(Sub::Release) = cli.cmd {
        return port::release(&cli.sysfs, &cli.port).with_context(|| format!("release {}", cli.port));
    }
    let listen = cli.listen.clone().context("--listen is required")?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(run(cli, listen))
}

async fn run(cli: Cli, listen: PathBuf) -> Result<()> {
    let name = listen.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "usb".into());
    if let Some(dir) = listen.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&listen); // stale socket from a crash
    // Start from a known state: the kernel drivers own the port, so descriptors are readable.
    let _ = port::release(&cli.sysfs, &cli.port);
    let listener = UnixListener::bind(&listen).with_context(|| format!("bind {}", listen.display()))?;
    let hooks = BusHooks::spawn(&name);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut store = DescStore::new(cli.state_dir.clone());
    let slot: Slot = Arc::default();
    // Cancel epoch: every real human report bumps it; Claude's driver stops on a change.
    let cancel = Arc::new(tokio::sync::watch::channel(0u64).0);
    let control = match &cli.control {
        Some(path) => {
            let l = bind_control(path, cli.control_group.as_deref())?;
            let (tx, mut rx) = mpsc::channel::<Inject>(16);
            let s = slot.clone();
            // Hands each command to the live session, or says there is none.
            tokio::spawn(async move {
                while let Some(i) = rx.recv().await {
                    let target = s.lock().unwrap().clone();
                    let Some(t) = target else {
                        if let Some(r) = i.reply {
                            let _ = r.send(Err("not connected: the VM has not opened this device".into()));
                        }
                        continue;
                    };
                    if let Err(e) = t.send(i).await {
                        if let Some(r) = e.0.reply {
                            let _ = r.send(Err("not connected: the VM session just ended".into()));
                        }
                    }
                }
            });
            let rng = cli.seed.map_or_else(Rng::from_clock, Rng::new);
            let d = Arc::new(tokio::sync::Mutex::new(Driver::new(tx, rng).cancel_on(cancel.subscribe())));
            Some(tokio::spawn(serve_control(l, d)))
        }
        None => None,
    };

    tokio::select! {
        r = serve(&cli, &listener, &hooks, &mut store, &slot, &cancel) => { eprintln!("theos-usbrelay: stopped: {r:?}"); }
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    // The usbredirect child (kill_on_drop) died with the dropped futures;
    // give it a moment to close the device, then hand the port back to the kernel.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = port::release(&cli.sysfs, &cli.port);
    let _ = std::fs::remove_file(&listen);
    if let (Some(c), Some(p)) = (control, &cli.control) {
        c.abort();
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

const DESC_TIMEOUT: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

fn backoff(fails: u32) -> Duration {
    (Duration::from_millis(250) * 2u32.saturating_pow(fails.min(10))).min(BACKOFF_MAX)
}

fn left(hooks: &BusHooks, cli: &Cli, last: &mut Option<(u16, u16)>) {
    if let Some((v, p)) = last.take() {
        hooks.vm_usb("USB device left the VM", &format!("{v:04x}:{p:04x} disconnected from port {}", cli.port), v, p, "disconnected");
    }
}

/// Wait for a device on the port, then up to DESC_TIMEOUT for every keyboard
/// interface's descriptor (re-probing so usbhid can bind). `Err` carries the
/// vid:pid and the endpoints still missing: fail closed.
async fn acquire(cli: &Cli, store: &mut DescStore, hooks: &BusHooks, last: &mut Option<(u16, u16)>) -> Result<UsbDev, ((u16, u16), Vec<u8>)> {
    loop {
        let Some(mut dev) = port::resolve(&cli.sysfs, &cli.port) else {
            left(hooks, cli, last);
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        };
        let deadline = tokio::time::Instant::now() + DESC_TIMEOUT;
        loop {
            let missing = store.complete(&mut dev);
            if missing.is_empty() {
                return Ok(dev);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(((dev.vid, dev.pid), missing));
            }
            let _ = port::release(&cli.sysfs, &cli.port);
            tokio::time::sleep(Duration::from_millis(250)).await;
            match port::resolve(&cli.sysfs, &cli.port) {
                Some(d) => dev = d,
                None => break, // vanished: back to waiting
            }
        }
    }
}

async fn serve(cli: &Cli, listener: &UnixListener, hooks: &BusHooks, store: &mut DescStore, slot: &Slot, cancel: &Cancel) -> Result<()> {
    let mut last: Option<(u16, u16)> = None;
    let mut fails = 0u32;
    loop {
        let (qemu, _) = listener.accept().await?;
        let dev = match acquire(cli, store, hooks, &mut last).await {
            Ok(d) => d,
            Err(((v, p), eps)) => {
                eprintln!("theos-usbrelay: keyboard {v:04x}:{p:04x} not relayed: no report descriptor for endpoints {eps:02x?}");
                hooks.vm_usb("keyboard not relayed: no report descriptor", &format!("{v:04x}:{p:04x} on port {}: endpoints {eps:02x?}", cli.port), v, p, "refused");
                drop(qemu);
                let _ = port::release(&cli.sysfs, &cli.port); // host keeps the keyboard
                tokio::time::sleep(backoff(fails)).await;
                fails += 1;
                continue;
            }
        };
        if last != Some((dev.vid, dev.pid)) {
            hooks.vm_usb("USB device attached to VM", &format!("{:04x}:{:04x} on port {}", dev.vid, dev.pid, cli.port), dev.vid, dev.pid, "attached");
            last = Some((dev.vid, dev.pid));
        }
        let ok = match session(cli, &dev, qemu, hooks.clone(), slot, cancel).await {
            Ok(()) => true,
            Err(e) => {
                eprintln!("theos-usbrelay: session ended: {e:#}");
                false
            }
        };
        // Device side is gone or QEMU left: hand the port back; QEMU reconnects.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = port::release(&cli.sysfs, &cli.port);
        if port::resolve(&cli.sysfs, &cli.port).is_none() {
            left(hooks, cli, &mut last);
        }
        if ok {
            fails = 0;
        } else {
            tokio::time::sleep(backoff(fails)).await;
            fails += 1;
        }
    }
}

async fn session(cli: &Cli, dev: &UsbDev, qemu: tokio::net::UnixStream, hooks: BusHooks, slot: &Slot, cancel: &Cancel) -> Result<()> {
    // usbredirect connects out (--to), so we listen first: no race on startup.
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let addr = tcp.local_addr()?;
    let _child = spawn_usbredirect(&cli.usbredirect, dev, addr.port())?;
    let (dev_side, _) = tokio::time::timeout(Duration::from_secs(10), tcp.accept())
        .await
        .context("usbredirect did not connect")??;
    dev_side.set_nodelay(true).ok();
    let layouts: HashMap<u8, Vec<KbdLayout>> = dev.layouts();
    let (tx, rx) = mpsc::channel(16);
    let extra = Extra {
        mouse: dev.mouse_layouts(),
        pace: dev.intervals.clone(),
        inject: cli.control.is_some().then_some(rx),
        cancel: Some(cancel.clone()),
    };
    if cli.control.is_some() {
        *slot.lock().unwrap() = Some(tx);
    }
    let r = relay_inject(qemu, dev_side, layouts, extra, hooks).await;
    *slot.lock().unwrap() = None;
    r
    // _child dropped here: usbredirect is killed (kill_on_drop)
}

fn spawn_usbredirect(bin: &str, dev: &UsbDev, port: u16) -> Result<Child> {
    let mut cmd = Command::new(bin);
    let parent = unsafe { libc::getpid() };
    // Never outlive a crashed daemon: an orphaned usbredirect would keep the device claimed.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may have died between fork and prctl: then PDEATHSIG never fires.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    cmd.arg("--device")
        .arg(format!("{}-{}", dev.busnum, dev.devnum))
        .arg("--to")
        .arg(format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn {bin}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_subcommand_accepts_port_and_sysfs_after_it() {
        let c = Cli::try_parse_from(["theos-usbrelay", "release", "--port", "1-2", "--sysfs", "/tmp/x"]).unwrap();
        assert!(matches!(c.cmd, Some(Sub::Release)));
        assert_eq!((c.port.as_str(), c.sysfs.to_str()), ("1-2", Some("/tmp/x")));
        let c = Cli::try_parse_from(["theos-usbrelay", "--port", "1-2", "release"]).unwrap();
        assert!(matches!(c.cmd, Some(Sub::Release)));
    }

    #[test]
    fn serve_form_parses() {
        let c = Cli::try_parse_from(["theos-usbrelay", "--port", "1-2", "--listen", "/run/theos/usbrelay/kbd.sock", "--state-dir", "/tmp/s"]).unwrap();
        assert!(c.cmd.is_none());
        assert_eq!(c.listen.unwrap().to_str(), Some("/run/theos/usbrelay/kbd.sock"));
        assert_eq!(c.state_dir.to_str(), Some("/tmp/s"));
        assert!(c.control.is_none());
        let c = Cli::try_parse_from(["theos-usbrelay", "--port", "1-2", "--listen", "/x", "--control", "/run/theos/usbrelay/kbd.ctl"]).unwrap();
        assert_eq!(c.control.unwrap().to_str(), Some("/run/theos/usbrelay/kbd.ctl"));
    }

    fn put(p: &std::path::Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_fails_closed_when_hid_descriptor_never_appears() {
        let t = tempfile::tempdir().unwrap();
        let dev = t.path().join("bus/usb/devices/1-2");
        for (f, v) in [("busnum", "1"), ("devnum", "7"), ("idVendor", "1038"), ("idProduct", "1610")] {
            put(&dev.join(f), v);
        }
        let i = t.path().join("bus/usb/devices/1-2:1.2");
        put(&i.join("bInterfaceClass"), "03");
        put(&i.join("bInterfaceProtocol"), "00");
        put(&i.join("ep_83/type"), "Interrupt");
        put(&i.join("ep_83/bEndpointAddress"), "83");
        let sysfs = t.path().to_str().unwrap();
        let state = t.path().join("state");
        let cli = Cli::try_parse_from(["theos-usbrelay", "--port", "1-2", "--sysfs", sysfs, "--state-dir", state.to_str().unwrap()]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let hooks = BusHooks::with_sender(tx, "kbd");
        let mut store = DescStore::new(state);
        let mut last = None;
        let start = tokio::time::Instant::now();
        let r = acquire(&cli, &mut store, &hooks, &mut last).await;
        assert_eq!(r.unwrap_err(), ((0x1038, 0x1610), vec![0x83]));
        assert!(start.elapsed() >= DESC_TIMEOUT);
        // acquire never starts usbredirect (session() does, only after Ok); and no attach event.
        assert!(rx.try_recv().is_err());
        assert!(last.is_none());
    }

    #[test]
    fn backoff_doubles_to_cap() {
        assert_eq!(backoff(0), Duration::from_millis(250));
        assert_eq!(backoff(2), Duration::from_secs(1));
        assert_eq!(backoff(20), BACKOFF_MAX);
    }
}

