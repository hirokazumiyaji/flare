use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

use flare::firestore::{Firestore, InMemoryFirestore, QueryCandidates, WriteOp};
use flare::value::{QueryFilter, QueryOp, QueryRef, QuerySource, Value};

fn main() {
    for width in [8, 512, 6000] {
        let path = "items/1".parse::<flare::DocumentPath>().unwrap();
        let data = (0..width)
            .map(|i| (format!("k{i}"), Value::Int(i)))
            .collect();
        let mut fs = InMemoryFirestore::default();
        fs.apply(vec![WriteOp::set(path.clone(), data).unwrap()])
            .unwrap();
        let Some(Value::Map(fields)) = fs.get(&path).unwrap() else {
            panic!("expected document");
        };
        assert_eq!(fields.len(), width as usize);
        let started = Instant::now();
        for _ in 0..10_000 {
            black_box(fs.get(black_box(&path)).unwrap());
        }
        println!(
            "fields={width} case=get ns/op={:.1}",
            started.elapsed().as_nanos() as f64 / 10_000.0
        );
    }

    for (size, iterations) in [(1_000usize, 500u32), (10_000, 170), (100_000, 30)] {
        let mut fs = InMemoryFirestore::default();
        fs.apply(
            (0..size)
                .map(|i| document(format!("unrelated/{i}"), i as i64))
                .chain((0..8).map(|i| document(format!("items/{i}"), i)))
                .collect(),
        )
        .unwrap();
        for (label, field, op, value, found) in [
            (
                "named-hit",
                "__name__",
                QueryOp::Eq,
                Value::from("items/3"),
                true,
            ),
            (
                "named-miss",
                "__name__",
                QueryOp::Eq,
                Value::from("items/missing"),
                false,
            ),
            (
                "named-list",
                "__name__",
                QueryOp::In,
                Value::from(vec![
                    Value::from("items/3"),
                    Value::from("items/missing"),
                    Value::from("unrelated/1"),
                    Value::from("items/3"),
                ]),
                true,
            ),
            ("scan", "n", QueryOp::Eq, Value::Int(3), true),
        ] {
            let query = QueryRef {
                source: QuerySource::Collection("items".parse().unwrap()),
                filters: vec![QueryFilter::new(field.parse().unwrap(), op, value).unwrap()],
                order_by: vec![],
                offset: None,
                limit: Some(1),
            };
            let expected: QueryCandidates = if found {
                vec![("items/3".parse().unwrap(), fields(3))]
            } else {
                vec![]
            };
            for operation in ["get", "count"] {
                let case = format!("{label}-{operation}");
                for _ in 0..3 {
                    assert_eq!(fs.run_query_bounded(&query, 8).unwrap(), expected);
                    assert_eq!(fs.count_query_bounded(&query, 8).unwrap(), i64::from(found));
                }
                let started = Instant::now();
                for _ in 0..iterations {
                    if operation == "get" {
                        black_box(fs.run_query_bounded(black_box(&query), 8).unwrap());
                    } else {
                        black_box(fs.count_query_bounded(black_box(&query), 8).unwrap());
                    }
                }
                println!(
                    "unrelated={size} case={case} iterations={iterations} ns/op={:.1}",
                    started.elapsed().as_nanos() as f64 / f64::from(iterations)
                );
            }
        }
    }
}

fn fields(n: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([("n".into(), Value::Int(n))])
}

fn document(path: String, n: i64) -> WriteOp {
    WriteOp::set(path.parse().unwrap(), fields(n)).unwrap()
}
