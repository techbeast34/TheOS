//! Once a second: CPU per core, memory, GPU, network, disk, top processes.

use super::Hub;
use crate::probe::{self, ProcSampler};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub async fn run(hub: Arc<Hub>) {
    // NVML and /proc reads are blocking; keep them off the async workers.
    let _ = tokio::task::spawn_blocking(move || sample_loop(hub)).await;
}

fn rates(prev: &HashMap<String, (u64, u64)>, cur: &[(String, u64, u64)], dt: f64, scale: f64) -> Vec<serde_json::Value> {
    cur.iter()
        .filter_map(|(n, a, b)| {
            let (pa, pb) = prev.get(n)?;
            Some(json!({"name": n,
                        "rx": ((a.saturating_sub(*pa)) as f64 * scale / dt).round(),
                        "tx": ((b.saturating_sub(*pb)) as f64 * scale / dt).round()}))
        })
        .collect()
}

fn sample_loop(hub: Arc<Hub>) {
    let gpu = probe::Gpu::open();
    let model = probe::cpu_model();
    let mut procs = ProcSampler::default();
    let mut cpu_prev = probe::cpu_times();
    let to_map = |v: Vec<(String, u64, u64)>| v.into_iter().map(|(n, a, b)| (n, (a, b))).collect::<HashMap<_, _>>();
    let mut net_prev = to_map(probe::net_dev());
    let mut disk_prev = to_map(probe::diskstats());
    let mut last = Instant::now();
    let mut tick: u64 = 0;
    let mut fs = probe::filesystems();
    let usage_now = || crate::cli::limits::usage_snapshot(std::path::Path::new("/run/user"), chrono::Utc::now().timestamp());
    let mut usage = usage_now();
    procs.sample();

    loop {
        std::thread::sleep(Duration::from_secs(1));
        let dt = last.elapsed().as_secs_f64().max(0.001);
        last = Instant::now();
        tick += 1;

        let cpu = probe::cpu_times();
        let cores: Vec<f64> = cpu.cores.iter().zip(cpu_prev.cores.iter()).map(|(b, a)| probe::pct(*a, *b)).collect();
        let total = probe::pct(cpu_prev.all, cpu.all);
        cpu_prev = cpu;

        let net = probe::net_dev();
        let net_rates = rates(&net_prev, &net, dt, 1.0); // bytes/s
        net_prev = to_map(net);
        let disk = probe::diskstats();
        let disk_rates = rates(&disk_prev, &disk, dt, 512.0); // sectors → bytes/s
        disk_prev = to_map(disk);
        if tick % 30 == 0 {
            fs = probe::filesystems();
        }
        if tick % 10 == 0 {
            usage = usage_now();
        }

        let mut ps = procs.sample();
        let nprocs = ps.len();
        ps.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(b.rss_mb.total_cmp(&a.rss_mb)));
        ps.truncate(14);

        hub.publish_telemetry(json!({
            "ts": crate::event::now_ts(),
            "cpu": {"model": model, "total_pct": total, "cores": cores, "temp_c": probe::cpu_temp()},
            "mem": probe::mem(),
            "gpu": gpu.as_ref().map(|g| g.read()).unwrap_or_default(),
            "net": net_rates,
            "disk": disk_rates,
            "fs": fs,
            "host": probe::host(),
            "procs": {"count": nprocs, "top": ps},
            "paused": hub.paused.load(std::sync::atomic::Ordering::Relaxed),
            "claude_usage": usage,
        }));
    }
}
