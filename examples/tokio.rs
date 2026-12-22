//! A Tokio service instrumented with parasite.
//!   cargo run --release --example tokio &
//!   parasite record --pid $! --cores 0,1,2,3 --until-exit --out tokio.txt && parasite report tokio.txt
//! Each request awaits a 200 us timer (waiting) and then does some work (running); `traced!` splits the two.
//! On the multi-threaded runtime a request may resume on another worker thread: the report counts it as "crossed".
use std::time::Duration;

async fn handle(i: u64) -> u64 {
    tokio::time::sleep(Duration::from_micros(200)).await;
    let _p = parasite::piece!("compute"); // a plain piece inside the async one
    parasite::spin_work(2_000, i)
}

fn main() {
    // Each thread's first mark calibrates (~20 ms): do it when the worker starts, not on the first request.
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_time()
        .on_thread_start(parasite::probe::register_thread)
        .build().unwrap().block_on(serve());
}

async fn serve() {
    // let a parasite attach first (examples only; a real service just runs)
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut tasks = vec![];
    for i in 0..20_000u64 {
        tasks.push(tokio::spawn(parasite::traced!("request", handle(i))));
        if i % 64 == 0 { tokio::task::yield_now().await; }
    }
    let mut sum = 0u64;
    for t in tasks { sum = sum.wrapping_add(t.await.unwrap()); }
    println!("done {sum}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    parasite::probe::cleanup();
}
