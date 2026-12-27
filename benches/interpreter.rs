use std::hint::black_box;
use std::time::Instant;

use flare::firestore::InMemoryFirestore;
use flare::lexer::lex_spanned;
use flare::parser::Parser;
use flare::Runtime;

fn main() {
    let mut source = format!("[{}]", vec![r#""order-id""#; 2000].join(","));
    for _ in 0..12 {
        source = format!(r##""#{{{source}}}""##);
    }
    let start = Instant::now();
    for _ in 0..10 {
        let tokens = lex_spanned(black_box(&source)).unwrap();
        let program = Parser::from_spanned(tokens).parse_program().unwrap();
        assert_eq!(black_box(program).len(), 1);
    }
    println!("  parse nested interpolation x10: {:?}", start.elapsed());

    let mut csv = Runtime::new(InMemoryFirestore::default());
    csv.set_repl_mode(true);
    csv.run(
        r#"row = ["東京","支払済み","青","製品,100","山田","2026-10-10"]
rows = range(0, 12000).map { |i| row }"#,
    )
    .unwrap();
    let generate = Parser::from_spanned(lex_spanned("CSV.generate(rows)").unwrap())
        .parse_program()
        .unwrap();
    let expected =
        flare::value::Value::from("東京,支払済み,青,\"製品,100\",山田,2026-10-10\n".repeat(12000));
    let start = Instant::now();
    for _ in 0..5 {
        assert_eq!(black_box(csv.eval_program(&generate).unwrap()), expected);
    }
    println!("  CSV.generate 12000 rows x5: {:?}", start.elapsed());

    csv.run("text = CSV.generate(rows)").unwrap();
    let parse = Parser::from_spanned(lex_spanned("CSV.parse(text)").unwrap())
        .parse_program()
        .unwrap();
    let rows = csv.run("rows").unwrap();
    let mut elapsed = std::time::Duration::ZERO;
    for _ in 0..5 {
        let start = Instant::now();
        let parsed = black_box(csv.eval_program(&parse).unwrap());
        elapsed += start.elapsed();
        assert_eq!(parsed, rows);
    }
    println!("  CSV.parse 12000 rows x5: {elapsed:?}");

    let mut runtime = Runtime::new(InMemoryFirestore::default());
    // The benchmarks define a function in one run and time it in the next.
    runtime.set_repl_mode(true);

    // 1. Recursion benchmark: fib(20)
    runtime
        .run(
            r#"
fn fib(n) {
    if n < 2 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}
"#,
        )
        .unwrap();

    let start = Instant::now();
    for _ in 0..5 {
        let val = black_box(runtime.run("fib(20)").unwrap());
        assert_eq!(val, flare::value::Value::Int(6765));
    }
    let recursion_elapsed = start.elapsed();

    runtime
        .run("fn combine(a, b = 2, c = 3) { a + b + c }")
        .unwrap();
    for call in ["combine(i, 2, 3)", "combine(i, c: 3, b: 2)", "combine(i)"] {
        let source = format!("range(0, 10000).map {{ |i| {call} }}.last()");
        let start = Instant::now();
        for _ in 0..5 {
            let value = black_box(runtime.run(&source).unwrap());
            assert_eq!(value, flare::value::Value::Int(10004));
        }
        println!("  {call} x50000: {:?}", start.elapsed());
    }

    // 2. Loop benchmark: array iteration via .each
    runtime
        .run("items = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]")
        .unwrap();
    let start = Instant::now();
    for _ in 0..100 {
        black_box(runtime.run("items.each { |x| x + 1 }").unwrap());
    }
    let loop_elapsed = start.elapsed();

    // 3. Method chain benchmark: map -> filter -> len
    let start = Instant::now();
    for _ in 0..100 {
        let val = black_box(
            runtime
                .run("items.map { |x| x * 2 }.filter { |x| x > 10 }.len()")
                .unwrap(),
        );
        assert_eq!(val, flare::value::Value::Int(14));
    }
    let method_chain_elapsed = start.elapsed();

    runtime.run(r#"row = {tags: ["first", "second"]}"#).unwrap();
    let source = "range(0, 10000).map { |i| row.tags.first.upcase.size }.last()";
    let start = Instant::now();
    for _ in 0..5 {
        let value = black_box(runtime.run(source).unwrap());
        assert_eq!(value, flare::value::Value::Int(5));
    }
    let lookup_elapsed = start.elapsed();

    let start = Instant::now();
    for _ in 0..5 {
        let val = black_box(
            runtime
                .run("range(0, 48000).map { |n| n + 1 }.reduce(0) { |acc, n| acc + n }")
                .unwrap(),
        );
        assert_eq!(val, flare::value::Value::Int(1_152_024_000));
    }
    let aggregate_elapsed = start.elapsed();

    let locals: String = (0..31).map(|n| format!("v{n} = i + {n}\n")).collect();
    let source = format!("range(0, 2500).map {{ |i|\n{locals}v30 + v0 }}.last()");
    let start = Instant::now();
    for _ in 0..5 {
        let value = black_box(runtime.run(&source).unwrap());
        assert_eq!(value, flare::value::Value::Int(5028));
    }
    println!("  32 bindings per block x12500: {:?}", start.elapsed());

    // 4. Range-driven iteration benchmark. Flare while bodies are
    // fresh block scopes per iteration (spec §5, #483), so counter
    // reassignment is not legal; `range(0, n).each { }` is the
    // documented replacement and exercises the same per-iteration
    // dispatch overhead the old bench measured.
    let start = Instant::now();
    for _ in 0..50 {
        let val = black_box(
            runtime
                .run("range(0, 100).map { |x| x + 1 }.len()")
                .unwrap(),
        );
        assert_eq!(val, flare::value::Value::Int(100));
    }
    let while_elapsed = start.elapsed();

    // 5. Large-array index scan: `xs[i]` inside a loop. This was quadratic
    // before issue #410 and is the documented 10,000-row query ceiling.
    let mut rt = Runtime::new(InMemoryFirestore::default());
    rt.set_repl_mode(true);
    rt.run("big = range(0, 10000)").unwrap();
    let start = Instant::now();
    let val = black_box(rt.run("range(0, 10000).map { |i| big[i] }.len()").unwrap());
    assert_eq!(val, flare::value::Value::Int(10_000));
    let index_scan_elapsed = start.elapsed();

    // 6. A large value read in a loop, which took quadratic time before issue
    // #568: as a receiver, as an argument, and as a field.
    rt.run("fn same(x) { x }\nrow = {items: big}").unwrap();
    let start = Instant::now();
    let reads = "range(0, 10000).each { |i| big.len() + same(big).len() + row.items.len() }";
    black_box(rt.run(reads).unwrap());
    let large_reads_elapsed = start.elapsed();

    rt.run(r#"wide = range(0, 512).map { |i| [i.to_s(), i] }.to_h()"#)
        .unwrap();
    for (operation, size) in [
        (r#"wide.delete("missing")"#, 512),
        (r#"wide.except("x", "y")"#, 512),
        ("{}.merge(wide)", 512),
        (r#"wide.delete("2").delete("3").delete("4")"#, 509),
    ] {
        let script = format!("range(0, 1200).sum {{ |i| {operation}.size() }}");
        let start = Instant::now();
        let value = black_box(rt.run(&script).unwrap());
        assert_eq!(value, flare::value::Value::Int(size * 1200));
        println!("  {operation} x1200: {:?}", start.elapsed());
    }

    // 7. ASCII string scan, quadratic before issue #569.
    rt.run(r#"text = range(0, 10000).map { |i| "0123456789" }.join()"#)
        .unwrap();
    let start = Instant::now();
    let scan = "range(0, 10000).each { |i| text[i] == text.slice(i, 1) && i < text.len() }";
    black_box(rt.run(scan).unwrap());
    let string_scan_elapsed = start.elapsed();

    for (expression, count) in [("i", 25000), ("if i % 2 == 1 { i }", 12500)] {
        rt.run(&format!(
            "values = range(0, 25000).map {{ |i| {expression} }}"
        ))
        .unwrap();
        let start = Instant::now();
        let result = black_box(
            rt.run("range(0, 100).sum { |i| values.compact.size }")
                .unwrap(),
        );
        assert_eq!(result, flare::value::Value::Int(count * 100));
        println!("  compact ({count} kept) x100: {:?}", start.elapsed());
    }

    println!("Interpreter Benchmarks:");
    println!("  recursion (fib(20) x5):           {recursion_elapsed:?}");
    println!("  loop (items.each x100):           {loop_elapsed:?}");
    println!("  method chain (map/filter/len x100): {method_chain_elapsed:?}");
    println!("  first/upcase/size x50000:         {lookup_elapsed:?}");
    println!("  aggregate (map/reduce 48000 x5):  {aggregate_elapsed:?}");
    println!("  range iteration (100 steps x50):  {while_elapsed:?}");
    println!("  index scan (big[i] x10000):       {index_scan_elapsed:?}");
    println!("  large value reads (3 x10000):     {large_reads_elapsed:?}");
    println!("  string scan (text[i] x10000):     {string_scan_elapsed:?}");

    for (label, text, iterations) in [
        ("ASCII 16000", "abcde".repeat(3200), 5),
        ("short Unicode", "日本🙂e\u{301}".to_owned(), 1000),
        ("Unicode 4000", "日本🙂e\u{301}".repeat(800), 5),
        ("Unicode 8000", "日本🙂e\u{301}".repeat(1600), 5),
        ("Unicode 16000", "日本🙂e\u{301}".repeat(3200), 5),
    ] {
        rt.run(&format!("text = \"{text}\"")).unwrap();
        let expected = flare::value::Value::from(text);
        let start = Instant::now();
        for _ in 0..iterations {
            let actual = black_box(
                rt.run("range(0, text.len()).map { |i| text[i] }.join()")
                    .unwrap(),
            );
            assert_eq!(actual, expected);
        }
        println!(
            "  verified scan ({label} x{iterations}): {:?}",
            start.elapsed()
        );
    }
}
