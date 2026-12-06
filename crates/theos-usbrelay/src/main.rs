//! theos-usbrelay: sits between QEMU's usb-redir socket and `usbredirect`,
//! filtering the Super+Escape pause chord, and follows the physical USB port
//! across re-enumeration (keyboard bootloader, new PID).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use theos_usbrelay::hid::KbdLayout;
use theos_usbrelay::hooks::BusHooks;
use theos_usbrelay::port::{self, UsbDev};
use theos_usbrelay::relay::relay;
use tokio::net::{TcpListener, UnixListener};
use tokio::process::{Child, Command};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// sysfs port name, e.g. 1-2
    #[arg(long)]
    port: String,
    /// Unix socket QEMU connects to (chardev socket, reconnect=1)
    #[arg(long)]
    listen: Option<PathBuf>,
    /// usbredirect binary
    #[arg(long, env = "THEOS_USBREDIRECT", default_value = "usbredirect")]
    usbredirect: String,
    /// sysfs root (tests)
    #[arg(long, default_value = port::SYSFS, hide = true)]
    sysfs: PathBuf,
    #[command(subcommand)]
    cmd: Option<Sub>,
}

#[derive(Subcommand)]
enum Sub {
    /// Re-probe the port's interfaces so the kernel HID driver rebinds (ExecStopPost).
    Release,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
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
    let listener = UnixListener::bind(&listen).with_context(|| format!("bind {}", listen.display()))?;
    let hooks = BusHooks::spawn(&name);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut cache: HashMap<(u16, u16), HashMap<u8, Vec<u8>>> = HashMap::new();

    tokio::select! {
        r = serve(&cli, &listener, &hooks, &mut cache) => { eprintln!("theos-usbrelay: stopped: {r:?}"); }
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    // The usbredirect child (kill_on_drop) died with the dropped futures;
    // give it a moment to close the device, then hand the port back to the kernel.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = port::release(&cli.sysfs, &cli.port);
    let _ = std::fs::remove_file(&listen);
    Ok(())
}

async fn serve(cli: &Cli, listener: &UnixListener, hooks: &BusHooks, cache: &mut HashMap<(u16, u16), HashMap<u8, Vec<u8>>>) -> Result<()> {
    let mut last: Option<(u16, u16)> = None;
    loop {
        let (qemu, _) = listener.accept().await?;
        // Wait for any device on the port (including a bootloader PID).
        let dev = loop {
            if let Some(d) = port::resolve(&cli.sysfs, &cli.port) {
                break d;
            }
            if let Some((v, p)) = last.take() {
                hooks.vm_usb("USB device left the VM", &format!("{v:04x}:{p:04x} disconnected from port {}", cli.port), v, p, "disconnected");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let dev = with_cached_descs(dev, cache);
        last = Some((dev.vid, dev.pid));
        hooks.vm_usb("USB device attached to VM", &format!("{:04x}:{:04x} on port {}", dev.vid, dev.pid, cli.port), dev.vid, dev.pid, "attached");
        if let Err(e) = session(cli, &dev, qemu, hooks.clone()).await {
            eprintln!("theos-usbrelay: session ended: {e:#}");
        }
        // Device side is gone or QEMU left: hand the port back; QEMU reconnects.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = port::release(&cli.sysfs, &cli.port);
        if port::resolve(&cli.sysfs, &cli.port).is_none() {
            if let Some((v, p)) = last.take() {
                hooks.vm_usb("USB device left the VM", &format!("{v:04x}:{p:04x} disconnected from port {}", cli.port), v, p, "disconnected");
            }
        }
    }
}

/// Once usbredirect owns the device the kernel's HID child (and its report
/// descriptor) is gone from sysfs, so remember descriptors per vid:pid.
fn with_cached_descs(mut dev: UsbDev, cache: &mut HashMap<(u16, u16), HashMap<u8, Vec<u8>>>) -> UsbDev {
    let key = (dev.vid, dev.pid);
    if dev.hid_descs.is_empty() {
        if let Some(c) = cache.get(&key) {
            dev.hid_descs = c.clone();
        }
    } else {
        cache.insert(key, dev.hid_descs.clone());
    }
    dev
}

async fn session(cli: &Cli, dev: &UsbDev, qemu: tokio::net::UnixStream, hooks: BusHooks) -> Result<()> {
    // usbredirect connects out (--to), so we listen first: no race on startup.
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let addr = tcp.local_addr()?;
    let _child = spawn_usbredirect(&cli.usbredirect, dev, addr.port())?;
    let (dev_side, _) = tokio::time::timeout(Duration::from_secs(10), tcp.accept())
        .await
        .context("usbredirect did not connect")??;
    dev_side.set_nodelay(true).ok();
    let layouts: HashMap<u8, Vec<KbdLayout>> = dev.layouts();
    relay(qemu, dev_side, layouts, hooks).await
    // _child dropped here: usbredirect is killed (kill_on_drop)
}

fn spawn_usbredirect(bin: &str, dev: &UsbDev, port: u16) -> Result<Child> {
    Command::new(bin)
        .arg("--device")
        .arg(format!("{}-{}", dev.busnum, dev.devnum))
        .arg("--to")
        .arg(format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn {bin}"))
}

