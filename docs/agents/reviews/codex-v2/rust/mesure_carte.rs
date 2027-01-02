//! Offline graph cost. Run beside map.rs from 8d8ec4d.
#![forbid(unsafe_code)]
use mimic_core::mesh;
mod map;
use map::{Call, Limits, Source, build};
use std::time::Instant;
fn main() {
    println!(
        "sources,calls_by_source,edges_out,edges_dropped,p50_build_us,p50_json_us,p50_svg_us,json_bytes,svg_bytes"
    );
    for (n, m) in [(25, 4), (250, 4), (1000, 4), (1000, 32), (1000, 64)] {
        let src = (0..n)
            .map(|i| Source {
                namespace: "shop".into(),
                deployment: format!("d{i:04}"),
                calls: (0..m)
                    .map(|j| Call {
                        authority: format!("s{j}.example.test:80"),
                        exchanges: 100,
                        errors: 2,
                        dsts: vec![],
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();
        let mut timings = [vec![], vec![], vec![]];
        let mut lens = [0; 4];
        for k in 0..12 {
            let t = Instant::now();
            let g = build(&src, None, &Limits::default());
            let ab = t.elapsed().as_micros();
            let t = Instant::now();
            let json = g.to_json();
            let aj = t.elapsed().as_micros();
            let t = Instant::now();
            let svg = g.to_svg();
            let av = t.elapsed().as_micros();
            lens = [g.edges.len(), g.dropped.edges, json.len(), svg.len()];
            assert_eq!(lens[0] + lens[1], n * m);
            if k > 0 {
                for (v, d) in timings.iter_mut().zip([ab, aj, av]) {
                    v.push(d);
                }
            }
        }
        for v in &mut timings {
            v.sort_unstable()
        }
        println!(
            "{n},{m},{},{},{},{},{},{},{}",
            lens[0], lens[1], timings[0][5], timings[1][5], timings[2][5], lens[2], lens[3]
        )
    }
}
