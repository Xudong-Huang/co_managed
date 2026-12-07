#![feature(test)]

extern crate test;

use co_managed::Manager;
use may::{coroutine, go};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use test::Bencher;

#[bench]
fn bench_new_and_drop_empty(b: &mut Bencher) {
    b.iter(|| {
        let manager = Manager::new();
        test::black_box(&manager);
        drop(manager);
    });
}

#[bench]
fn bench_add_and_drop_64(b: &mut Bencher) {
    // Warm up the may runtime pool before benchmarking.
    let warmup = Manager::new();
    for _ in 0..64 {
        warmup.add(|| coroutine::sleep(Duration::from_millis(1)));
    }
    drop(warmup);

    b.iter(|| {
        let manager = Manager::new();
        for _ in 0..64 {
            manager.add(|| loop {
                coroutine::sleep(Duration::from_millis(10));
            });
        }
        drop(manager);
    });
}

#[bench]
fn bench_long_lived_churn_64(b: &mut Bencher) {
    let manager = Manager::new();
    let done = Arc::new(AtomicUsize::new(0));

    // Warm up slots/coroutines once.
    for _ in 0..64 {
        let counter = done.clone();
        manager.add(move || {
            counter.fetch_add(1, Ordering::Release);
        });
    }
    while done.load(Ordering::Acquire) < 64 {
        std::thread::yield_now();
    }

    let mut target = 64usize;
    b.iter(|| {
        target += 64;
        for _ in 0..64 {
            let counter = done.clone();
            manager.add(move || {
                counter.fetch_add(1, Ordering::Release);
            });
        }
        while done.load(Ordering::Acquire) < target {
            std::thread::yield_now();
        }
    });

    drop(manager);
}

#[bench]
fn bench_concurrent_add_4_threads_x_32(b: &mut Bencher) {
    let warmup = Manager::new();
    for _ in 0..128 {
        warmup.add(|| coroutine::sleep(Duration::from_millis(1)));
    }
    drop(warmup);

    b.iter(|| {
        let manager = Arc::new(Manager::new());
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let manager = manager.clone();
                std::thread::spawn(move || {
                    for _ in 0..32 {
                        manager.add(|| loop {
                            coroutine::sleep(Duration::from_millis(10));
                        });
                    }
                })
            })
            .collect();

        for t in threads {
            t.join().unwrap();
        }
        drop(manager);
    });
}

#[bench]
fn bench_concurrent_add_4_coroutines_x_32(b: &mut Bencher) {
    let warmup = Manager::new();
    for _ in 0..128 {
        warmup.add(|| coroutine::sleep(Duration::from_millis(1)));
    }
    drop(warmup);

    b.iter(|| {
        let manager = Arc::new(Manager::new());
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let manager = manager.clone();
                go!(move || {
                    for _ in 0..32 {
                        manager.add(|| loop {
                            coroutine::sleep(Duration::from_millis(10));
                        });
                    }
                })
            })
            .collect();

        for w in workers {
            w.wait();
        }
        drop(manager);
    });
}
