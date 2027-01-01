//! Run with cargo run --locked --release -p xboard-protocols --example render_bench
//! Optional arguments: sample count, output directory (for byte comparisons).
use std::hint::black_box;
use std::time::Instant;

use xboard_protocols::{ClientProtocolFlag, NodeConfig, UserSubscriptionInfo, render_subscription};

fn main() {
    let mut args = std::env::args().skip(1);
    let samples = args.next().map_or(7, |s| s.parse::<usize>().unwrap());
    let out = args.next().map(std::path::PathBuf::from);
    assert!(samples > 0);
    if let Some(dir) = &out {
        std::fs::create_dir_all(dir).unwrap();
    }
    let user = UserSubscriptionInfo::default();
    for (size, distinct) in [
        (50, 50),
        (1000, 1000),
        (1000, 10),
        (1000, 1),
        (5000, 1),
        (10000, 1),
    ] {
        let nodes: Vec<_> = (0..size)
            .map(|i| NodeConfig {
                id: i,
                name: format!("Region {}", i % distinct),
                node_type: "trojan".into(),
                host: format!("node-{i}.example.org"),
                port: 443,
                ports: None,
                password: None,
                created_at: 1700000000,
                tags: vec![],
                protocol_settings: serde_json::json!({"tls": 1, "network": "tcp"}),
            })
            .collect();
        let render =
            |input| render_subscription(&user, input, ClientProtocolFlag::General).unwrap();
        let expected = render(nodes.clone());
        assert!(!expected.2.is_empty());
        if let Some(dir) = &out {
            std::fs::write(
                dir.join(format!("{size}-{distinct}.json")),
                serde_json::to_vec(&expected).unwrap(),
            )
            .unwrap();
        }
        let mut times = Vec::with_capacity(samples);
        for _ in 0..samples {
            let input = nodes.clone();
            let start = Instant::now();
            let result = black_box(render(input));
            times.push(start.elapsed());
            assert_eq!(result, expected);
        }
        times.sort_unstable();
        println!(
            "nodes={size} distinct={distinct} bytes={} median={:?} min={:?} max={:?}",
            expected.2.len(),
            times[samples / 2],
            times[0],
            times[samples - 1]
        );
    }
}
