//! Local, bounded image and video jobs. The codec runs in a separate process.
#[path = "media_worker/mod.rs"]
mod media_worker;

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    media_worker::run().await
}
