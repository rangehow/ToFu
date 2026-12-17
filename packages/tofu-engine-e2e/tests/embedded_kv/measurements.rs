//! Keep the original per-window readings so every summary can be reproduced.
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Debug, Copy, Clone, PartialEq)]
pub(super) struct Stats {
    pub count: usize,
    pub median_ns: f64,
    pub p95_ns: u128,
}

struct Sample {
    label: &'static str,
    elapsed_ns: u128,
    warmup: bool,
}

#[derive(Default)]
pub(super) struct Samples(Vec<Sample>);

impl Samples {
    fn push(&mut self, label: &'static str, elapsed_ns: u128) {
        self.0.push(Sample {
            label,
            elapsed_ns,
            warmup: false,
        });
    }

    pub fn elapsed(&mut self, label: &'static str, start: Instant) {
        self.push(label, start.elapsed().as_nanos());
    }

    pub fn timed<T>(&mut self, label: &'static str, run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = run();
        self.elapsed(label, start);
        result
    }

    pub fn batches<I: IntoIterator>(
        &mut self,
        total: &'static str,
        batch: &'static str,
        batches: I,
        mut run: impl FnMut(I::Item),
    ) {
        let start = Instant::now();
        for item in batches {
            self.timed(batch, || run(item));
        }
        self.elapsed(total, start);
    }

    pub fn read_windows(&mut self, mut window: impl FnMut(&mut Self)) {
        let start = self.0.len();
        window(self);
        for sample in &mut self.0[start..] {
            sample.warmup = true;
        }
        for _ in 0..10 {
            window(self);
        }
    }

    pub fn record_leg(&mut self, leg: Self) {
        // Output stays outside the measured intervals, including end-to-end time.
        for sample in &leg.0 {
            println!("{} {} ns", sample.label, sample.elapsed_ns);
        }
        self.0.extend(leg.0);
    }

    pub fn summary(&self) -> BTreeMap<&'static str, Stats> {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for sample in &self.0 {
            if !sample.warmup {
                groups
                    .entry(sample.label)
                    .or_default()
                    .push(sample.elapsed_ns);
            }
        }
        groups
            .into_iter()
            .map(|(label, mut readings)| {
                readings.sort_unstable();
                let count = readings.len();
                let lower = readings[(count - 1) / 2];
                let upper = readings[count / 2];
                let median_ns = (lower + upper) as f64 / 2.0;
                let p95_ns = readings[(count * 95).div_ceil(100) - 1];
                (
                    label,
                    Stats {
                        count,
                        median_ns,
                        p95_ns,
                    },
                )
            })
            .collect()
    }
}

#[test]
fn summaries_use_order_statistics_and_exclude_each_legs_warmup() {
    let mut samples = Samples::default();
    for leg in 0..6 {
        let mut windows = (1..=10).rev().map(|n| leg * 10 + n);
        let mut elapsed = std::iter::once(10_000).chain(&mut windows);
        samples.read_windows(|samples| samples.push("read", elapsed.next().unwrap()));
        samples.push("open", leg + 1);
    }
    let stats = samples.summary();
    assert_eq!(
        stats["read"],
        Stats {
            count: 60,
            median_ns: 30.5,
            p95_ns: 57
        }
    );
    assert_eq!(
        stats["open"],
        Stats {
            count: 6,
            median_ns: 3.5,
            p95_ns: 6
        }
    );
}
