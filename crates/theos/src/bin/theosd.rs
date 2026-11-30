#[tokio::main]
async fn main() {
    if let Err(e) = theos::daemon::run().await {
        eprintln!("theosd: {e:#}");
        std::process::exit(1);
    }
}
