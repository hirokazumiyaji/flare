use std::collections::BTreeMap;
use std::time::Instant;

use flare::firestore::{Firestore, InMemoryFirestore, WriteOp};
use flare::limits::DEFAULT_MAX_QUERY_RESULTS;
use flare::value::{Direction, QueryRef, QuerySource, Value};

const DOCUMENT_COUNT: usize = 1_000;
const PAYLOAD_BYTES: usize = 4 * 1024;
const WARMUP_ITERATIONS: usize = 3;
const MEASURED_ITERATIONS: usize = 20;
/// Below `DOCUMENT_COUNT`, so that the scan stops early with an error.
const TIGHT_LIMIT: usize = DOCUMENT_COUNT / 2;

fn main() {
    let payload = "x".repeat(PAYLOAD_BYTES);
    let writes = (0..DOCUMENT_COUNT)
        .map(|index| {
            let path = format!("items/{index:05}").parse().unwrap();
            let data = BTreeMap::from([
                ("active".to_string(), Value::Bool(true)),
                ("payload".to_string(), Value::from(payload.clone())),
            ]);
            WriteOp::set(path, data).unwrap()
        })
        .collect();
    let mut firestore = InMemoryFirestore::default();
    firestore.apply(writes).unwrap();

    let all = QueryRef {
        source: QuerySource::Collection("items".parse().unwrap()),
        filters: vec![],
        order_by: vec![],
        offset: None,
        limit: None,
    };
    let first = QueryRef {
        limit: Some(1),
        ..all.clone()
    };

    println!(
        "{DOCUMENT_COUNT} documents of {PAYLOAD_BYTES} bytes, {MEASURED_ITERATIONS} runs each"
    );
    // `Runtime` calls the bounded methods, unless `max_query_results` is unlimited.
    measure("count, default limit", || {
        let count = firestore.count_query_bounded(&all, DEFAULT_MAX_QUERY_RESULTS);
        assert_eq!(count.unwrap(), DOCUMENT_COUNT as i64);
    });
    measure("count, no limit", || {
        assert_eq!(firestore.count_query(&all).unwrap(), DOCUMENT_COUNT as i64);
    });
    measure("count, over the limit", || {
        assert!(firestore.count_query_bounded(&all, TIGHT_LIMIT).is_err());
    });
    measure("get limit(1), default limit", || {
        let rows = firestore.run_query_bounded(&first, DEFAULT_MAX_QUERY_RESULTS);
        assert_eq!(rows.unwrap().len(), 1);
    });
    measure("get limit(1), no limit", || {
        assert_eq!(firestore.run_query_page(&first).unwrap().len(), 1);
    });
    measure("get limit(1), over the limit", || {
        assert!(firestore.run_query_bounded(&first, TIGHT_LIMIT).is_err());
    });
    ordered_pages();
}

fn ordered_pages() {
    const ROWS: usize = 10_000;
    let mut firestore = InMemoryFirestore::default();
    let writes = (0..ROWS)
        .map(|i| {
            let path = format!("ranks/{i:05}").parse().unwrap();
            let rank = (i * 617 % ROWS) as i64;
            WriteOp::set(path, BTreeMap::from([("rank".into(), Value::Int(rank))])).unwrap()
        })
        .collect();
    firestore.apply(writes).unwrap();
    println!("{ROWS} documents ordered by rank");
    for (offset, limit) in [
        (0, 1),
        (0, 10),
        (5_000, 10),
        (9_000, 10),
        (9_990, 1),
        (ROWS, 10),
        (0, ROWS),
    ] {
        let query = QueryRef {
            source: QuerySource::Collection("ranks".parse().unwrap()),
            filters: vec![],
            order_by: vec![("rank".parse().unwrap(), Direction::Asc)],
            offset: Some(offset),
            limit: Some(limit),
        };
        let rows = firestore.run_query_page(&query).unwrap();
        let ranks = rows.iter().map(|(_, fields)| fields["rank"].clone());
        let expected = (offset..(offset + limit).min(ROWS)).map(|i| Value::Int(i as i64));
        assert!(ranks.eq(expected));
        measure(&format!("offset {offset} limit {limit}"), || {
            let page = firestore.run_query_page(&query).unwrap();
            assert_eq!(page.len(), rows.len());
        });
    }
}

fn measure(label: &str, mut run: impl FnMut()) {
    for _ in 0..WARMUP_ITERATIONS {
        run();
    }
    let mut times: Vec<_> = (0..MEASURED_ITERATIONS)
        .map(|_| {
            let started = Instant::now();
            run();
            started.elapsed()
        })
        .collect();
    times.sort();
    let median = times[times.len() / 2];
    println!("{label:<30} median {median:?}, min {:?}", times[0]);
}
