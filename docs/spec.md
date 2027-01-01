# Flare Language Specification / API Reference

This document is the **sole authoritative specification** for flare. If the README, examples, or tests disagree with it, update the implementation or documentation to match this specification. Update this document in the same commit whenever behavior changes.

Target version: 0.1.0 (MVP)

- [1. Overview](#1-overview)
- [2. Script Structure](#2-script-structure)
- [3. Values and Types](#3-values-and-types)
- [4. Literals and Expressions](#4-literals-and-expressions)
- [5. Variables, Functions, and Control Flow](#5-variables-functions-and-control-flow)
- [6. Firestore API](#6-firestore-api)
- [7. Queries](#7-queries)
- [8. Batch / Transaction](#8-batch--transaction)
- [9. Timestamp API](#9-timestamp-api)
- [10. CLI (`fl`)](#10-cli-fl)
- [11. Auth API](#11-auth-api)
- [12. Backends](#12-backends)
- [13. Execution Budgets and Trust Boundaries](#13-execution-budgets-and-trust-boundaries)
- [14. Out of Scope (MVP)](#14-out-of-scope-mvp)
- [15. Known Limitations and Implementation Notes](#15-known-limitations-and-implementation-notes)
- [16. Cloud Storage API](#16-cloud-storage-api)
- [17. IO and Data Format APIs](#17-io-and-data-format-apis)

## 1. Overview

flare is an mruby-inspired scripting language for working with Firestore. It is not fully compatible with mruby; it provides only the lightweight subset needed for Firestore operations.

```ruby
set("users/1", {name: "alice", age: 20})
rows = col("users").where("age", ">=", 20).limit(10).get()
puts "found #{rows}"
```

## 2. Script Structure

- Source code is UTF-8 text. One leading UTF-8 BOM (`U+FEFF`) is stripped before lexing, so a file saved by a Windows editor behaves the same as one without. Only the first byte sequence is stripped; later BOM characters stay in the source as ordinary unexpected characters.
- Statements are separated by a newline or `;`. LF, CRLF, and CR each count as one newline and end a line comment. String literals preserve their original line endings.
- Newlines are ignored **inside** map literals `{ ... }`, array literals `[ ... ]`, argument lists `( ... )`, function and block parameter lists, grouping parentheses `( expr )`, and index brackets `[ ... ]`, as in Ruby. Newlines within an **expression** used as an element, value, or argument are also ignored, so literals and argument lists may span multiple lines. Newlines before or after a **binary operator or postfix** `.` / `[]` remain part of the same expression. Inside these delimiters, a newline before the arguments does not change which function or method is called. Newlines around `:` in maps and keyword arguments and `=` in parameter defaults are also ignored. **Trailing commas** are allowed (`{a: 1,}`, `[1, 2,]`, `f(a, b, )`):
  ```ruby
  set("users/1", {
    name: "a",
    tags: [
      "x",
      "y",
    ],
  })
  [1
    + 2]
  m = {value: 1}
  [
    m
      .value
  ]
  ```
  In contrast, newlines remain statement separators inside `{ ... }` statement blocks for `fn`, `if`, `while`, and methods with blocks. Newlines outside delimiters also separate statements. Inside delimiters, `;` is not equivalent to a newline; elements are separated only by commas, so forms such as `[;1]` are errors.
- Outside every delimiter, a newline also continues the expression when (a) the line ends with a binary operator (`+`, `-`, `*`, `/`, `%`, `==`, `!=`, `<`, `<=`, `>`, `>=`, `&&`, `||`), (b) the line ends with `.` or `&.`, or (c) the next line starts with `.` or `&.`. Newlines before and after the keywords `else` and `rescue` are ignored too, so such a clause may start on the line after the preceding block. Method-chain and arithmetic continuations can therefore be written without wrapping parentheses:
  ```ruby
  col("users")
    .where("age", ">=", 20)
    .order_by("age")
    .get()
  ```
  Both `.` and `&.` can start a continuation line. A line beginning with `-`, `[`, or `(` starts a new statement after a complete expression. For example, `x` followed by `[0]` on the next line is two statements.
- `#` starts a comment that continues to the end of the line, except inside string literals.
- The program result is the value of the last evaluated statement. If `return` executes at the top level, its value is the result. A `return` propagated out of a block also stops the remaining top-level statements and becomes the program result.
- The `fl` CLI prints the evaluation result to stdout as `=> <inspect representation>` unless `--quiet` is set.

### Porting Ruby scripts

Flare supports a subset of Ruby syntax with immutable bindings and brace-delimited blocks. These expressions show some rules to keep in mind when porting a script.

| Expression | Flare result | Rule |
|---|---|---|
| `[1, 2][-1]` | `nil` | Indices start at zero. Use `[1, 2].last` for the final element. |
| `[-7 / 2, -7 % 2]` | `[-3, -1]` | Integer division truncates toward zero. |
| `"a,,".split(",")` | `["a", "", ""]` | An explicit separator preserves trailing empty fields. |
| `{size: 9}.size` | `9` | A bare name on a Map reads the field. Use `{size: 9}.size()` for the entry count. |
| `"  a  b ".split` | `["a", "b"]` | Omitting the separator splits on runs of Unicode whitespace. |

`puts("a\n")` writes two newlines after `a`. Use `IO.print` to preserve the exact text, as in the [sales report](../examples/scripts/13_sales_report.fl).

### Upgrading Flare

A call that used to raise an unknown-method error can now succeed. For example, `try { [3, 1, 2].min() } rescue { -1 }` returned `-1` before Flare had `Array.min`. It now returns `1`, and `[].min()` returns `nil` without entering `rescue`. Run these branches with representative data when upgrading. `fl --check` only checks syntax.

If the rule is to return `-1` for an empty list of integers, test for that case explicitly. This example returns `[-1, 1]` both before and after the addition of `min`.

```ruby
fn minimum_or_missing(values) {
  if values.len() == 0 { -1 } else { values.sort().first() }
}
[minimum_or_missing([]), minimum_or_missing([3, 1, 2])]
```

Once every target supports `min`, use `if values.empty? { -1 } else { values.min }` to avoid sorting. For Maps, `row.size` still reads a field and `row.size()` calls the method. Use `row.key?("size")` to distinguish a missing field from one that holds `nil`.

Rust embedders that match exhaustively on tokens or expressions need to handle `lexer::Token::SafeDot`, `ast::ExprKind::SafeFieldAccess` and `ast::ExprKind::SafeCall` for `&.`. If you depend on query order, use `Firestore::run_query_page`. The candidate order from `Firestore::run_query` is unspecified and can change when a query looks up paths directly.

## 3. Values and Types

| Type | Example | Description |
|----|----|------|
| Int | `42` | 64-bit signed integer. **Numbers are integers only** (Float is unsupported). |
| Str | `"hello"` / `'hello'` | UTF-8 string |
| Bytes | `bytes("fire")` / `bytes([0, 255])` | Arbitrary immutable byte sequence independent of UTF-8 strings; Storage content round-trips losslessly. Strings become UTF-8 bytes; every integer array element must be in `0..=255`. Decode back with `b.to_str()` (errors on invalid UTF-8) or `b.to_array()` (bytes as Ints). |
| Bool | `true` / `false` | Boolean |
| Nil | `nil` | No value. `get` for a missing document also returns nil. |
| Array | `[1, 2, "a"]` | Sequence of arbitrary values |
| Map | `{name: "a", age: 1}` | Dictionary with string keys, stored in key order |
| Timestamp | `timestamp(100)` / `now()` | Unix seconds (integer); no nanosecond precision |
| Function | `fn f(a) { a }` | User-defined function. `type_of` returns `"Function"`. |
| Module | `Firestore`, `Auth`, `Storage`, `IO`, `File`, `JSON`, `CSV`, `YAML` | Immutable namespace value whose methods use the current Runtime's configured service. `type_of` returns `"Module"`. |

Special values for Firestore operations:

| Type | Creation | Description |
|----|---------|------|
| DocRef | `doc("users/1")` | Document reference |
| CollectionRef | `col("users")` | Collection reference |
| CollectionGroupRef | `col_group("members")` | Collection group reference |
| QueryRef | `col(..).where(..)`, etc. | Query under construction |
| ServerTimestamp | `server_timestamp()` | Sentinel resolved to the commit request time. All such sentinels in one write / batch / transaction commit use the same time. |
| ArrayUnion / ArrayRemove | `array_union([..])` / `array_remove([..])` | Array field transform sentinels |
| DeleteField | `delete_field()` | Field deletion sentinel (`update` and merge `set` only) |
| Increment | `increment(n)` | Numeric increment sentinel |
| Opaque | (Cannot be created; emulator reads only) | Display-only value for field types not supported by flare, such as `double` / `geo_point` (`Double(1.5)`, etc.). Cannot be written. Data format codecs never produce `Opaque`: non-integer or out-of-range numbers are parse errors (§17.2). |
| AuthSession | `auth_sign_up(...)` / `auth_sign_in(...)` | Auth session containing a user record and its ID / refresh token. Tokens are redacted by `inspect` (§11). |
| RedactedToken | (Cannot be created; access `session.id_token`) | Redacted token projection (`<redacted:id_token>`). The raw token is never exposed to scripts (§11). |

The five sentinels (ServerTimestamp / ArrayUnion / ArrayRemove / DeleteField / Increment) are valid only as **direct field values** in the `data_map` of `set` / `create` / `update`. Only `update` and merge `set` accept `delete_field()`. Sentinels are invalid inside nested Maps / Arrays (both backends return an error). `set` / `create` / `update` recursively validate the data map and reject values Firestore cannot store, such as `Func`, queries, or `Opaque`, without staging them or sending them to the backend (`unsupported value in write`). `where` refuses the same values and the sentinels (`unsupported value in query`).

When the emulator backend reads a document containing field types flare does not support, it converts them instead of rejecting the entire document: `bytes` becomes a lossless first-class `Bytes` value; `double` / `geo_point` become display-only `Opaque` values (for example, `Double(1.5)` or `GeoPoint(35.7, 139.7)`); and a `reference` in the same database becomes a relative-path `DocRef` (references to another project or database become an `Opaque` `Reference(...)` value). A script can show an `Opaque` value, but neither write it back nor use it in a `where`. Storage `bytes([...])` is `Value::Bytes`; downloaded bytes retain their individual values.

### Truthiness

Only `false` and `nil` are false. Everything else is true, including `0`, `""`, and `[]`.

## 4. Literals and Expressions

### Integer Literals

Only decimal notation is supported. Write negative values with unary minus (`-5`, `-(a + b)`). The lexer reports `integer literal out of range` for literals outside the i64 range. `-9223372036854775808` (`i64::MIN`) cannot be written as a literal because its positive part is out of range; write it as `0 - 9223372036854775807 - 1`. If unary negation overflows (for example, applying `-` to `i64::MIN`), it reports `integer overflow`.

A single underscore may separate decimal digits: `1_000_000`, `1_2_34`, and `-1_000` are valid. Leading zeros remain decimal (`0_010` is `10`). Consecutive or trailing underscores (`1__000`, `1_`) report `integer separator must be between digits` at the underscore without a following digit. `_1` remains an identifier. Each grouped integer is one token, including inside interpolation. This syntax applies only to literals; `"1_000".to_i()` and `to_i("1_000")` still report `invalid integer: 1_000`.

```ruby
batch_size = 1_000
maximum = 1_000_000
"#{maximum / batch_size}"  # => "1000"
```

### String Literals

Strings use double or single quotes and may contain real newlines, preserving their original line endings.

Double-quoted strings decode `\n`, `\r`, `\t`, `\"`, and `\\`. With other escapes, `\x` becomes `x`. Use `#{expression}` to insert the result of an expression.

```ruby
name = "fire"
"hello #{name} #{1 + 2}"  # => "hello fire 3"
```

- The contents of `#{}` must be **one expression**; statements or multiple expressions are errors.
- Write `\#{` to escape `#{` and include it literally.
- Interpolation inside a map literal **key** (`{"k#{1}": v}`) is an error.

Single-quoted strings keep `#{...}` literally. They decode only `\'` and `\\`. Other backslashes remain literal, including those in `\n`, `\"`, and `\#{`. Double quotes need no escaping.

```ruby
'hello #{1}'             # => "hello #{1}"
'{"message": "hello"}'   # => "{\"message\": \"hello\"}"
'it\'s a backslash: \\'  # => "it's a backslash: \\"
"value: #{'#{1}'}"       # => "value: #{1}"
{'#{1}': 'literal key'}
```

### Array and Map Literals

```ruby
[1, 2, "a"]
{name: "alice", "with space": 1, nested: {a: [1]}}
```

Map keys must be identifiers or string literals. Values may be any expression. A repeated key is a parse error (`duplicate map key: <name>`), also when it is written once as an identifier and once as a string literal: `{a: 1, "a": 2}`.

An identifier key with no value expression, as in `{team:, total:}`, reads the same-named variable (`{team: team, total: total}`). Quoted keys still require values. Explicit values, including expressions on following lines inside delimiters, take precedence over this shorthand.

### Byte Sequences

`bytes([0, 255, 128])` creates `Bytes` from an array of Int values in `0..=255`, and `bytes("fire")` creates `Bytes` by explicitly converting a UTF-8 string. There is no implicit conversion from string literals to UTF-8 byte sequences; use explicit `bytes(str)` or `bytes(array)`.

### Indexing (`expr[expr]` and `m.key`)

Maps and Arrays support indexing. Indexing is a postfix operation like a method call, can be chained, and works on any expression, including the result of `get()`:

```ruby
m = {name: "alice", nested: {a: [1, 2]}}
m["name"]          # => "alice"
m["nested"]["a"][1]  # => 2
m.dig("nested", "a", 1)  # => 2
m.name             # => "alice" (syntactic sugar for m["name"] on Maps only)

s = "hello"
s[0]               # => "h"
s[4]               # => "o"
s[5]               # => nil

rows = col("users").get()
rows[0]["__name__"]  # => "users/1" (query-result Map indexing; __name__ is accessed the same way)
```

- Map indices must be **Str**; Array and Str indices must be **Int**. A type mismatch is an error.
- Missing keys and out-of-range indices return **nil**, as in Ruby. Negative indices also return nil.
- Indexing a receiver other than Map, Array, or Str is an error (`unsupported index receiver`).
- A bare `m.key` reads a field on a Map or AuthSession, even when the field shares a name with a method such as `keys` or `fetch`. A missing field returns **nil**.
- Parentheses, arguments, a block, or a trailing `?` select a method. For example, `m.keys()` lists the keys and `m.fetch "id"` looks up `"id"`. An unknown Map method reports `unknown map method: ...`.
- On a module, the bare form calls the function without arguments: `Auth.current_user` is `Auth.current_user()`. A function that needs an argument or a block says so.
- On other values, `receiver.method` calls the method without arguments or a block. It uses the same contracts, service checks, and execution budgets as an explicit method call. Required arguments or blocks and unknown methods produce the usual positioned errors. The receiver is evaluated once, before the implicit dispatch enters the call-depth budget. Map and AuthSession field reads consume no calls, including missing fields.

```ruby
set("users/alice", {name: "alice"})
rows = col("users").get
rows.first.name           # => "alice"
col("users").first.name   # => "alice"
" hi ".trim.upcase        # => "HI"
bytes([1, 2]).len          # => 2
[].first                  # => nil
[].len                    # => 0
{}.len                    # => nil (Map field; use {}.len() for size)
```

`"hi".contains` fails at the receiver's position with `string method contains is missing positional arguments: expected 1, got 0`; `[1].map` requires a block. With `max_call_depth: 0`, `[1].len` fails with a positioned call-depth budget error while `{len: 1}.len` still returns `1`. Inside a user function, the implicit dispatch consumes another call-depth slot. Query methods such as `col("users").get` also retain service availability, staging, and query-result budget checks.

### Safe navigation

`&.` evaluates the receiver once. If it is `nil`, the result of that step is `nil`. Arguments, the block and the method body do not run. Any other receiver, including `false`, follows the rules for `.`. A bare Map field still reads a key. Only the step written with `&.` is guarded.

```ruby
user = get("users/guest")
user&.profile&.name&.trim    # nil if the document, profile or name is missing
user&.tags&.map { |s| s.upcase }
nil&.unknown(raise("unused"))  # => nil
false&.nil?                    # => false
```

Each step uses the same parser and evaluation depth limits as its `.` counterpart. An explicit call still enters the call-depth guard and checks duplicate keyword names before evaluating the receiver. A line ending in `&.` continues at the REPL.

### Operators and Precedence (Low to High)

| Precedence | Operator | Supported types |
|----------|--------|--------|
| 1 (lowest) | `\|\|` | Any value (short-circuits and returns the operand itself, as in Ruby) |
| 2 | `&&` | Any value (short-circuits and returns the operand itself) |
| 3 | `==` `!=` | Any values (structural equality) |
| 3 | `>` `<` `>=` `<=` | Int / Timestamp / Bytes / Str pairs (Bytes use unsigned-byte lexicographic order, Str use UTF-8 lexicographic order); other types are errors |
| 4 | `+` `-` | `+`: Int pairs / Str pairs (concatenation) / Array pairs (concatenation). `-`: Int pairs / Timestamp − Timestamp → Int (difference in seconds). Other types are errors |
| 5 | `*` `/` `%` | Int only. `/` and `%` **truncate toward zero**: `-7 / 2 == -3`, `-7 % 2 == -1` (Ruby and mruby return `-4` / `1`); this matters for shard arithmetic such as `hash % n` when `hash` can be negative. `/ 0` and `% 0` report `division by zero`. |
| 6 | `!` `-` (unary) | `!v` accepts any value and returns `Bool(!truthy(v))`. `-v` accepts Int only (`integer overflow` on overflow). |
| 7 (highest) | `.method(...)` / `&.method(...)` / `expr[expr]` | Method calls and indexing (see §4, Indexing) |

- `&&` returns its left operand if false (`false` / `nil`) without evaluating the right operand; otherwise it evaluates and returns the right operand.
- `||` returns its left operand if truthy without evaluating the right operand; otherwise it evaluates and returns the right operand.
- Unary `!` / `-` are right-associative: `!!x` means `!(!x)` and `--5` means `-(-5)`. The lexer distinguishes `!=` (`a != b` is a comparison) from `!` (`!a` is negation).
- Truthiness follows §3: only `false` and `nil` are false.
- Unary minus cannot be used as the first argument of a call without parentheses. `puts -1` is parsed as `puts - 1` (subtraction), so use parentheses to pass a negative value (`puts(-1)`). `!` is allowed (`puts !x` means `puts(!x)`).
- Method calls bind tighter than unary minus: `-1.times { |i| puts i }` parses as `-(1.times { |i| puts i })`, so the block runs once with `i = 0` and the overall expression is `-1`. Wrap the receiver to iterate on a negated value (`(-1).times { ... }`, which does nothing because the receiver is negative).

If an arithmetic operation (`+`, `-`, `*`, `/`, `%`) on Int values exceeds the i64 range, it reports `integer overflow` (it does not panic in debug builds). `/ 0` and `% 0` report `division by zero`.

### Expression Evaluation Order for Calls

- Reject duplicate keywords before evaluating the receiver. Then resolve the receiver exactly once, validate the call contract (the number of arguments, the names of keywords, and the block with the number of its parameters) and service/context requirements, and only then evaluate arguments. A function call without a receiver also validates duplicate keywords and its call contract before evaluating arguments.
- Evaluate arguments, positional and keyword alike, **from left to right in source order**. The parser preserves them as one ordered sequence and allows them to be interleaved. Evaluate each argument expression exactly once.
- Evaluation order and parameter binding order are separate. In a function call, positional values fill parameters from left to right first; keywords then fill matching parameters by name. Thus, for `fn f(b, a) { ... }`, `f(a: first(), second())` evaluates `first()` then `second()`, but binds the positional value to `b` and the keyword value to `a`.
- If evaluating a receiver or argument expression fails, return that error without evaluating the remaining expressions. If receiver evaluation or receiver type validation fails, later argument side effects do not occur. If the receiver succeeds and a later argument fails, side effects already caused by evaluating the receiver remain.

## 5. Variables, Functions, and Control Flow

### Variables (Immutable)

```ruby
a = 1
a = 2   # Error: reassignment is not allowed: a
```

- Variables cannot be reassigned. Function names share the same namespace and cannot be redefined. An assignment to a name that is taken fails before its right-hand side runs.
- Defining a function with a built-in name (`puts`, `raise`, `get`, `set`, `create`, `update`, `delete`, `batch`, `transaction`, `doc`, `col`, `col_group`, `array`, `range`, `len`, `now`, `timestamp`, `bytes`, `server_timestamp`, `array_union`, `array_remove`, `delete_field`, `increment`, `storage_upload`, `storage_download`, `storage_metadata`, `storage_exists`, `storage_delete`, `auth_sign_up`, `auth_sign_in`, `auth_current_user`, `auth_sign_out`, `to_s`, `inspect`, `type_of`, `to_i`, or one of the global aliases in [Global Built-in Aliases](#global-built-in-aliases)) errors with `cannot redefine builtin: <name>`. Built-in calls always take precedence.
- **Variables and parameters named like a built-in are allowed, but a `name(...)` call always resolves to the built-in.** `len = fn(x) { 99 }\nlen([1])` returns `1` (the built-in `len`), and `fn g(puts) { puts(5) }` calls the built-in `puts` instead of the parameter. For Firestore callbacks this is a trap: a parameter named `get` / `set` / `create` / `update` / `delete` can only be read as data; `get(...)` always runs Firestore. Pick a parameter name that is not a built-in when the value is a callable you intend to call.
- **Module names (`Firestore`, `Auth`, `Storage`, `IO`, `File`, `JSON`, `CSV`, `YAML`) can be rebound as variables.** `JSON = 1\nJSON.parse("1")` errors with `unknown int method: parse` — the local shadows the Module for property access. Module values are not reserved; avoid rebinding them unless you have a specific reason.
- Assigning to a name visible from an outer scope inside a function errors; shadowing is not allowed. **Function parameters** may have the same names as outer variables.
- Parameter names cannot repeat within a function or block definition. Duplicate parameters cause a parse or definition error.

### Global Built-in Aliases

The following 11 names are registered as global built-ins. They are reserved names on the same terms as the core built-ins above, so `fn <name>() { ... }` errors with `cannot redefine builtin: <name>`. They are retained for backwards compatibility; each one delegates to the module API described in §17 and accepts the same arguments and keywords as its module-function equivalent.

| Global alias | Arguments | Module-function equivalent |
|------|------|------|
| `io_file()` | 0 | `IO.File` (module value; equivalent to evaluating the module path) |
| `io_read(path, binary: false)` | 1–2 | `IO.read(path, binary: false)` (alias of `IO.File.read`) |
| `io_write(path, content)` | 2 | `IO.write(path, content)` (alias of `IO.File.write`) |
| `file_read(path, binary: false)` | 1–2 | `File.read(path, binary: false)` (alias of `IO.File.read`) |
| `file_write(path, content)` | 2 | `File.write(path, content)` (alias of `IO.File.write`) |
| `json_parse(str)` | 1 | `JSON.parse(str)` |
| `json_generate(value, pretty: false)` | 1–2 | `JSON.generate(value, pretty: false)` |
| `csv_parse(str, headers: false, delimiter: ",")` | 1–3 | `CSV.parse(str, headers: false, delimiter: ",")` |
| `csv_generate(rows, headers: columns, delimiter: ",")` | 1–3 | `CSV.generate(rows, headers: columns, delimiter: ",")` |
| `yaml_parse(str)` | 1 | `YAML.parse(str)` |
| `yaml_generate(value)` | 1 | `YAML.generate(value)` |

`io_read`, `file_read`, `json_generate`, `csv_parse`, and `csv_generate` accept their first option either positionally or as a keyword, but not both. The optional CSV `delimiter` must be named. The corresponding module methods use the same contract. `csv_generate` can omit `headers` to include all Map keys in their existing order. `io_file()` returns the `File` module value and does not read a file.

### Scope Rules (Static Scope)

A function can see only the **global scope and its parameters**. It cannot see the caller’s local variables or locals defined in another function (static scope, as in Ruby):

```ruby
fn f() { x }
fn g() { x = 1
  f() }
g()      # Error: undefined variable: x
```

- Functions can read global variables and recurse by referring to a globally defined function.
- Assigning to an already visible name (global, parameter, or function local) inside a function errors. A name that exists only in the caller can be defined as a function local.
- Block parameters (`each`, `map`, etc.) follow the same rule and may reuse outer names. Block bodies can read outer-scope variables because they are evaluated in the caller’s environment.
- **Constructs that create a nested scope:**
  - `fn` bodies open a fresh function scope (no caller locals are visible).
  - Method-call blocks (`each`, `map`, `times`, `sort_by`, etc.) open a block scope per iteration; the block parameters and any local binding introduced in the body are invisible outside the block.
  - `while` opens a fresh block scope **per iteration**: `while cond { n = get(...) }` is valid because `n` is a new local each time. Assigning to a name that already exists in an outer scope still errors with `reassignment is not allowed`. Exception: a `while` at the REPL top level runs its body in the top-level scope, where the REPL allows rebinding, so `i = 0` followed by `while i < 3 { i = i + 1 }` works at the prompt (§10).
  - `try { ... } rescue |e| { ... }` opens a block scope for each of the `try` and `rescue` bodies; the rescue parameter is local to the rescue scope.
  - `batch { ... }` and `transaction { ... }` open a block scope for the body.
  - `if` / `else` do **not** open a new scope: `if true { q = 1 }; q` sees `q`. This is the one exception; use it to compute a value in a conditional and read it afterward.

### State Between Runs

A `Runtime` can run several scripts, one after the other. Each `run` / `eval_program` starts with an empty top-level scope: it sees no variable or function of an earlier script, whether that one succeeded or failed. What the scripts did to the services stays: documents, objects, and the signed-in user. A host that runs scripts for different users needs separate services for them.

`Runtime::set_repl_mode(true)` keeps the top-level scope from run to run, as the REPL does (§10). The live-binding budget (§13) then covers everything still bound.

### Function Definitions, Anonymous Functions, and Calls

```ruby
fn add(a, b = 0) { return a + b }   # default argument b = 0; return is optional
add(2, 3)
add(a: 2, b: 3)                    # Ruby-style keyword arguments
add(5)                             # Uses default value for b (returns 5)
puts "x"                           # Parentheses may be omitted

# Anonymous functions (first-class values)
f = fn(x, step = 1) { x + step }
f(10)                              # 11
(fn(x) { x * 2 })(3)               # 6
```

- Positional and keyword arguments can be mixed. Positional values bind first, then keywords bind by name. Missing, extra, or unknown arguments error.
- A keyword with no value expression reads the same-named variable: `CSV.parse(source, headers:)` means `CSV.parse(source, headers: headers)`. This also works without parentheses, as in `CSV.parse source, headers:`. The shorthand uses normal variable scope and reports an undefined name at the label; `nil` and `false` are passed as values rather than omitted arguments.
- Calls without parentheses also work in `if`, `else if`, and `while` conditions, including predicate names and mixed positional/keyword arguments, with the same evaluation and binding order as other calls: `if positive 1 { true }`, `else if positive? n: 1 { true }`, `while below limit: 3 { advance() }`.
- In a condition, the following `{ ... }` belongs to the control-flow body. To use a block call within a condition, enclose it in a delimiter, as in `if ([1].any { |n| n > 0 }) { true }`.
- Calls without parentheses retain indexing and subtraction precedence: `if values[0] { ... }` indexes a value, and `if n - 1 { ... }` subtracts. Pass a negative first positional argument with parentheses, as in `if positive(-1) { ... }`.
- **Default arguments**: Parameters can define defaults using `param = expr` (e.g. `fn f(a, b = 2)`). Default expressions are evaluated at call time only when the argument is omitted. They are evaluated in the function scope where only globals are visible (they cannot access other parameters or caller locals). Parameters without defaults cannot follow parameters with defaults.
- **Anonymous functions**: `fn(params) { body }` expressions create anonymous functions as first-class `Func` values. They follow Flare's static scope rules (only global variables and function parameters are accessible; caller locals are not captured).
- Built-in module calls accept the same keyword arguments as their global aliases. Other receiver methods keep their documented contracts; query and collection methods do not accept keywords.
- Both `.` and `&.` accept arguments without parentheses using the same rules as function calls. Examples include `IO.print "text"`, `CSV.parse text, delimiter: ";"`, and `q = col("orders").where "paid", "==", true`. A nil receiver with `&.` skips all arguments and its block.
- Use parentheses for a negative number, Array or Map as the first argument, as in `[1].contains(-1)`, `[[1]].contains([1])`, and `m.merge({a: 1})`. `m.n -1` remains subtraction and `m.arr [0]` remains indexing. A condition still ends at its body, and a new statement starts on the next line outside delimiters.
- Calls without parentheses consume following comma-separated arguments. A chain after the final argument applies to that argument. Use `pair(m.fetch("a"), 9)` to separate outer arguments and `"a,b".split(",").len` to chain on a call result. Use parentheses to make nested block binding explicit, as in `m.fetch(identity("missing")) { |key| key }`.
- The parameter list may be omitted, as in `fn name { ... }`.
- An array literal cannot be the **first argument of a call without parentheses**. `puts [1, 2]` is parsed as indexing `puts[1, 2]`; pass arrays with parentheses, as `puts([1, 2])`.

### Method Calls with Blocks and Iteration

Method calls can take a block with `|params|`. Block parameters are bound in a new scope and may reuse outer variable names, following the parameter rules above. Since variables cannot be reassigned, use `map` to collect iteration results:

```ruby
rows = col("users").where("active", "==", true).get()
rows.each { |row| update(row["__name__"], {seen: true}) }   # Side effect for each item; returns nil
doubled = [1, 2, 3].map { |n| n * 2 }                       # New Array with each item transformed
total = len(rows)                                            # Number of items
```

On Array, Str, Bytes, and Map, `.size()` and `.length()` are aliases for `.len()`: they return an Int and accept no arguments, keywords, or blocks. Strings count Unicode scalar values (so `"é".length()` is `2`), Bytes count bytes, Arrays count items, and Maps count entries. Parentheses may be omitted for Array, Str, and Bytes. Map `.size` and `.length` remain field reads, including when those fields exist; use `.size()` or `.length()` to count entries. There are no global `size` or `length` builtins.

| Expression | Description |
|----|------|
| `array.each { \|item\| ... }` | Evaluates the block with each item bound to its parameter; returns nil. **Can be used directly on query results (`.get()`).** |
| `array.map { \|item\| expr }` | Returns a new Array of block results for each item |
| `array.group_by { \|item\| key }` | Returns a Map from string keys to Arrays of original items, preserving order within each group. Map keys are sorted |
| `array.tally` | Counts string occurrences in one pass, returning a Map with sorted keys. An empty Array returns `{}`. |
| `array.filter { \|item\| expr }` | Returns a new Array of items for which the block evaluates to a truthy value |
| `array.filter_map { \|item\| expr }` | Evaluates the block once per item, in order. Keeps the results except `nil` and `false`. For example, `col("orders").get().filter_map { \|row\| row.amount }` skips missing amounts and keeps zero. |
| `array.flat_map { \|item\| expr }` | Evaluates a one-parameter block once per item, in order, and expands Array results by one level into a new Array. Keeps non-Arrays, including `nil` and `false`, and leaves the input unchanged. Result limits apply as items enter the flattened Array. Each input item consumes one loop iteration. |
| `array.partition { \|item\| expr }` | Returns `[matches, rest]`. Calls the block once per item in order. The first Array holds the original items with truthy results and the second holds the others, both in input order. `[1, 2, 3].partition { \|x\| x > 1 }` returns `[[2, 3], [1]]`. An empty Array gives `[[], []]`. |
| `array.find { \|item\| expr }` | Returns the first item for which the block evaluates to a truthy value, or nil if none matches |
| `array.contains(val)` | Returns Bool indicating whether the array contains `val` |
| `array.join(sep = "")` | Joins array elements as a string using the separator |
| `array.to_h()` | Builds a Map from two-element `[Str, value]` pairs. For duplicate keys the last value wins. An empty Array returns `{}`. Malformed pairs raise an error. |
| `array.dig(index, ...)` / `map.dig(key, ...)` | Traverses nested Arrays and Maps with the indexing rules in §4. Missing keys, out-of-range indices (including negatives), and intermediate nil return nil. Terminal values, including false and nil, are preserved. |
| `array.len()` / `len(array)` | Number of items (Int) |
| `array.sort()` | Returns a new Array with elements sorted using the total ordering (same order as `order_by`) |
| `array.min` / `array.max` / `array.minmax` | Returns the minimum, maximum, or `[minimum, maximum]` using the same total ordering as `sort`. Empty Arrays return `nil`, `nil`, or `[nil, nil]`. Ties keep the first item. Each method scans once without sorting or changing the input, accepts no arguments, keywords, or blocks, and supports optional parentheses. Wall-clock and result size limits apply; no loop iterations are consumed. For example, `[3, 1, 2].minmax` returns `[1, 3]`. |
| `array.sort_by { \|item\| expr }` | Returns a new Array stably sorted by the keys evaluated by the block |
| `array.min_by { \|item\| expr }` | Returns the original item with the smallest key in `sort_by` order. Returns nil for an empty Array and keeps the first item on ties. |
| `array.max_by { \|item\| expr }` | Returns the original item with the largest key in `sort_by` order. Returns nil for an empty Array and keeps the first item on ties. |
| `array.reverse()` | Returns a new Array with elements in reverse order |
| `array.first()` | Returns the first item in the Array, or nil if empty |
| `array.last()` | Returns the last item in the Array, or nil if empty |
| `array.take(n)` / `array.drop(n)` | Returns the first `n` items (`take`) or the remaining items (`drop`), in order. The count must be a non-negative Int. Counts past the end give the whole Array for `take` and `[]` for `drop`. For example, `rows.drop(1).take(5)` skips a header and returns up to five rows. |
| `array.slice(start, len)` | Returns a subarray of up to `len` elements starting at index `start`; truncated to the available range when `start` or `start + len` is past the end. Neither may be negative |
| `array.uniq()` | Returns a new Array with duplicate elements removed, preserving first-seen order |
| `array.flatten()` | Returns a new Array with one level of nested arrays flattened |
| `array.compact()` / `map.compact()` | Removes only top-level `nil` elements or values. Preserves `false`, zero, empty strings, nested containers, and the original input. |
| `array.any { \|item\| expr }` | Requires a one-parameter block. Returns Bool indicating whether any result is truthy; false for an empty Array |
| `array.all { \|item\| expr }` | Requires a one-parameter block. Returns Bool indicating whether all results are truthy; true for an empty Array |
| `array.any?` / `array.any? { \|item\| expr }` | Returns Bool indicating whether any element (or result of an optional one-parameter block) is truthy; false for an empty Array. For example, `rows.any? { \|row\| row.paid }` |
| `array.all?` / `array.all? { \|item\| expr }` | Returns Bool indicating whether all elements (or results of an optional one-parameter block) are truthy; true for an empty Array |
| `array.none?` / `array.none? { \|item\| expr }` | Returns Bool indicating whether no element (or result of an optional one-parameter block) is truthy; true for an empty Array. For example, `[false, nil].none?` returns true |
| `array.one?` / `array.one? { \|item\| expr }` | Returns Bool indicating whether exactly one element (or result of an optional one-parameter block) is truthy; false for an empty Array. Stops at the second truthy result. For example, `[nil, 0, false].one?` returns true |
| `map.each { \|key, value\| ... }` | Visits each entry in sorted key order; returns nil |
| `map.map { \|key, value\| expr }` | Returns an Array of block results in sorted key order, including `nil` and `false` |
| `map.select { \|key, value\| expr }` / `map.reject { \|key, value\| expr }` | Returns a Map of the original entries whose block results are truthy (`select`) or falsey (`reject`). For example, `row.reject { \|k,v\| k.start_with?("_") }` removes fields starting with an underscore. |
| `map.transform_values { \|value\| expr }` | Returns a new Map with the same keys and transformed values, including `nil` and `false` |
| `map.keys()` | Returns an Array of all keys in the Map |
| `map.values()` | Returns an Array of all values in the Map |
| `map.values_at(key, ...)` | Returns values in the requested key order, preserving repeats and stored nil and false; missing keys yield nil. With no keys, returns an empty Array. |
| `map.has_key(key)` | Returns Bool indicating whether the Map contains the string key |
| `map.fetch(key)` / `map.fetch(key, default)` | Returns the value for a string key, preserving stored `nil` and `false`. A missing key returns `default`, or raises a positioned, rescuable runtime error `key not found: <key>` when no default or block is supplied. |
| `map.fetch(key) { ... }` / `map.fetch(key) { \|key\| ... }` | Runs the block exactly once only for a missing key and returns its result. A single block parameter receives the missing key. If both a default argument and block are supplied, the block wins for a missing key. |
| `map.entries()` | Returns an Array of `[key, value]` pairs, sorted by key |
| `map.delete(key)` | Returns a copy of the Map with `key` removed |
| `map.merge(other)` | Returns a new Map with entries from `other` merged into a copy of `self`; on key collision, the value in `other` wins |
| `map.slice(key, ...)` | Returns a new Map containing only the specified existing keys. With no keys, returns an empty Map. |
| `map.except(key, ...)` | Returns a new Map excluding the specified keys. With no keys, returns a copy of the Map. |
| `map.len()` / `len(map)` | Number of Map entries (Int) |
| `str.split([sep])` | With no separator, splits on runs of Unicode whitespace and omits empty pieces: `" a\t b\r\n".split` is `["a", "b"]`; empty or whitespace-only input gives `[]`. An explicit separator stays literal and keeps empty pieces: `"a,,b,".split(",")` is `["a", "", "b", ""]`, and `" a  b ".split(" ")` is `["", "a", "", "b", ""]`. An empty `sep` gives Unicode scalar characters without leading/trailing empty pieces |
| `str.chars()` | Same as `str.split("")`: `"日本é".chars` is `["日", "本", "e", "́"]`; empty input gives `[]`. Combining marks and joined emoji remain separate Unicode scalars |
| `str.lines()` | Returns lines split inclusively on LF, preserving CRLF and blank lines: `"a\r\n\nb".lines` is `["a\r\n", "\n", "b"]`. Empty input gives `[]`; a final LF adds no extra empty item. Lone CR stays within its line |
| `str.each_line { \|line\| ... }` | Visits the same LF-inclusive lines as `lines`, in order, without building an Array. Returns the original string on normal completion and skips the block on empty input. Requires exactly one block parameter and accepts no arguments or keywords. Only visited lines consume loop iterations. Block `return` and errors stop iteration immediately. Value and live binding limits apply (§13). |
| `str.chomp()` | Returns a copy with only one trailing CRLF, LF, or CR removed. Other whitespace and earlier line endings remain: `" a\n\n".chomp` is `" a\n"`. The source string is unchanged |
| `str.starts_with(prefix)` | Returns Bool indicating whether the string begins with prefix |
| `str.ends_with(suffix)` | Returns Bool indicating whether the string ends with suffix |
| `str.contains(substr)` | Returns Bool indicating whether the string contains substr |
| `str.upcase()` | Returns a copy of the string converted to uppercase |
| `str.downcase()` | Returns a copy of the string converted to lowercase |
| `str.replace(from, to)` | Returns a copy of the string with all occurrences of `from` replaced by `to`. An empty `from` occurs before every character and at the end |
| `str.delete_prefix(prefix)` | Removes one literal prefix. `"users/users/a".delete_prefix("users/")` returns `"users/a"`. |
| `str.delete_suffix(suffix)` | Removes one literal suffix. `"orders.csv.csv".delete_suffix(".csv")` returns `"orders.csv"`. |
| `str.slice(start, len)` | Returns a substring of up to `len` Unicode characters starting at `start`; truncated to the available range when `start` or `start + len` is past the end. Neither may be negative |
| `str.trim()` / `str.strip()` | Returns a copy of the string with leading and trailing Unicode whitespace removed. `" a\t b ".strip.split` is `["a", "b"]` |
| `str.len()` / `len(str)` | Number of Unicode characters in the string (Int) |
| `len(bytes)` / `bytes.len()` | Number of Bytes bytes |
| `bytes.to_str()` | Decodes the Bytes as UTF-8 and returns a Str. Invalid UTF-8 errors at the offending byte offset (`invalid UTF-8 at byte N`); replacement characters are not inserted. |
| `bytes.to_array()` | Returns an Array of Int where each element is one byte in `0..=255`. |
| `val.to_s()` / `to_s(val)` | String representation of the value (matching string interpolation) |
| `val.inspect()` / `inspect(val)` | Developer-oriented inspect string representation |
| `val.type_of()` / `type_of(val)` | Type name as string (`"Int"`, `"Str"`, `"Bool"`, `"Nil"`, `"Array"`, `"Map"`, `"Timestamp"`, `"Bytes"`, etc.) |
| `str.to_i()` / `to_i(val)` | Parses base-10 integer from string or returns integer as-is |
| `range(end)` / `range(start, end[, step])` | Returns an Array of Int from start to end (exclusive), bounded by `max_value_nodes` |
| `n.times { \|i\| ... }` | Evaluates the block `n` times with index `0..n-1` (or 0 block parameters); returns `n` |
| `array.reduce(init) { \|acc, item\| expr }` | Accumulates elements with initial accumulator `init` (or first item if omitted). Alias: `inject`. |
| `array.count` / `array.count(value)` / `array.count { \|item\| expr }` | Returns the length, the number of items equal to `value` under `==`, or the number of truthy block results. |
| `array.sum([initial]) { \|item\| expr }` | Sums integers, optionally transforming each item with a one-parameter block. `initial` defaults to 0; an empty Array returns it. The initial value and each added value must be integers; overflow errors as for `+`. Each source item consumes one loop iteration. |
| `array.each_slice(n) { \|chunk\| ... }` | Requires a positive Int and a one-parameter block, including for empty Arrays. Yields consecutive Arrays of at most `n` items in order, including the final remainder, without changing the source. Empty Arrays never call the block; normal completion returns nil. Allocates only the current slice and consumes one loop iteration per yielded slice. A block `return` exits the enclosing function immediately; errors stop iteration. Slices use the usual value and live binding limits (§13). |
| `array.each_with_index { \|item, i\| ... }` | Evaluates the block with each item and its 0-based index (Int); returns nil |
| `array.map_with_index { \|item, i\| expr }` | Returns a new Array of block results for each item and its 0-based index (Int) |
| `array.select { \|item\| expr }` | Alias for `filter` |
| `array.reject { \|item\| expr }` | Returns a new Array of items for which the block evaluates to a falsey value |
- `contains`, `has_key`, `starts_with`, `ends_with`, `str.contains`, `map.delete`, `map.merge`, `to_s(val)`, `inspect(val)`, `type_of(val)`, `to_i(val)` take exactly 1 argument. `array.slice`, `str.slice`, `str.replace` take exactly 2 arguments. `str.split`, `array.join`, `array.reduce`, and `array.sum` take 0 or 1 argument. `range` takes 1 to 3 arguments.
- `str.delete_prefix` and `str.delete_suffix` require one positional Str argument and accept no keywords or blocks. Matching is exact, with no Unicode normalization. An empty or unmatched argument leaves the value unchanged. The usual value limits apply (§13).
- `dig` accepts one or more positional keys. Each Map needs a Str key and each Array needs an Int index. `"a.b"` names a single key. Traversing a scalar raises an error. All arguments are evaluated before traversal, even if a key is missing. Like indexing, `dig` uses no loop iterations.
- A block is required for `each`, `map`, `group_by`, `filter_map`, `flat_map`, `filter`, `select`, `reject`, `partition`, `find`, `each_with_index`, `map_with_index`, `reduce`, `inject`, `sort_by`, `min_by`, `max_by`, `any`, `all`, and `int.times`. The number of block parameters must match the number supplied by the caller (`[1].each { \|a, b\| ... }` errors; **this is checked even for empty arrays**).
- `map.slice` and `map.except` take any number of positional Str keys. They accept no keywords or blocks. Both ignore missing and duplicate keys, preserve nil and false, and copy only retained entries in sorted key order. Keys are literal (`"a.b"` is one key). Key type checks follow argument evaluation. Neither method consumes loop iterations. Value and live binding limits apply (§13). Bare `row.slice` and `row.except` read fields. For example, `col("sales").get.map { |row| row.slice("team", "amount") }` projects existing fields, and `row.except("__name__", "memo")` removes metadata and notes from a copy.
- `map.values_at` takes any number of positional Str keys, no keywords or blocks. Keys are literal (`"a.b"` is one key), and key type checks follow normal argument evaluation. It preserves the input Map and consumes no loop iterations. Value and live binding limits count every output occurrence, including repeated values. Bare `row.values_at` reads a field; use parentheses for the method. For ordered CSV cells with missing columns kept in place, `CSV.generate(rows.map { |row| row.values_at("team", "amount", "paid") })` emits `east,5,\nwest,,false\n` when `rows` is `[{team: "east", amount: 5}, {team: "west", paid: false}]`.
- `map.fetch` takes 1 or 2 positional arguments, no keywords, and an optional block with zero or one parameter. Call shape and block arity are checked before arguments run, even on a hit. Receiver, key, and default expressions use normal evaluation order; the default expression runs even on a hit or when a block is supplied. `return` from an argument or the fallback block propagates normally. Bare `m.fetch` reads a Map field, as with other Map field names; use parentheses to call the method.
- `each`, `map`, `group_by`, `filter_map`, `flat_map`, `filter`, `select`, `reject`, `partition`, `find`, `each_with_index`, `map_with_index`, `int.times`, `sort_by`, `min_by`, `max_by`, `any`, `all`, `any?`, `all?`, `none?`, `one?`, `array.len()`, `array.sort()`, `array.reverse()`, `array.first()`, `array.last()`, `array.uniq()`, `array.flatten()`, `array.tally()`, `array.to_h()`, `map.keys()`, `map.values()`, `map.len()`, `map.entries()`, `str.trim()`, `str.strip()`, `str.chars()`, `str.lines()`, `str.chomp()`, `str.len()`, `str.upcase()`, `str.downcase()`, `val.to_s()`, `val.inspect()`, `val.type_of()`, `str.to_i()`, `bytes.len()`, `bytes.to_str()`, `bytes.to_array()` take no positional arguments.
- Array `min_by` and `max_by` require exactly one block parameter, evaluate each key once in source order, and retain only the best key and original item. Each visit consumes one loop iteration and uses the normal block budgets. A block error or `return` propagates immediately, skipping later items.
- Array `any`, `all`, `any?`, `all?`, `none?`, and `one?` visit items in source order and stop as soon as the answer is determined. Only `false` and `nil` are falsey. Each visited item consumes one loop iteration. A block error or `return` propagates immediately. The optional blocks of `any?`, `all?`, `none?`, and `one?` must have exactly one parameter, checked even for empty Arrays. These quantifiers accept no positional or keyword arguments.
- `str.split` accepts only an optional positional Str separator; `str.chars`, `str.strip`, `str.lines`, and `str.chomp` accept no arguments. These string methods accept no keywords or blocks. Split results, `chars`, and `lines` check the array node plus one node per piece against `max_value_nodes` before allocating the result. `lines` and `chomp` support omitted parentheses and chaining, and use the usual value limits (§13).
- Use `File.read("report.txt").each_line { |line| IO.print line }` to process an already loaded string one line at a time. Use `File.read("report.txt").lines.map { |line| line.chomp }` when an Array of lines is needed. Both read the whole file as before; `each_line` avoids the additional line Array.
- `array.count` takes zero or one positional argument and an optional one-parameter block. A supplied value (including nil) takes precedence over the block. The block's arity is still checked before argument evaluation, even on an empty Array. With no arguments or block, the length takes no loop iterations. Otherwise each item costs one iteration, in order, without keeping matching items. Errors and `return` propagate immediately. For Firestore query counts, see §7.
- `array.sum` accepts an optional block with exactly one parameter, checked even for empty arrays. It evaluates the initial argument before the block and visits items once in source order without an intermediate Array. A block `return` exits the enclosing function and stops summation.
- Assigning to an outer-scope name inside a block errors, consistent with variable immutability.
- A `return` inside a block exits the block and becomes the return value of the **enclosing function**. Iteration in `each` / `map` / `reduce` / `times` / `find` / `filter` / `filter_map` / `flat_map` / `group_by` / `transform_values` / `sort_by` / `min_by` / `max_by` / `any` / `all` / `any?` / `all?` / `none?` / `one?` stops there, so later items are not processed. This propagation applies only when returning from a block to an outer function. A `Return` within the function itself (the body or a block in that body) is consumed as that function’s result. A nested block’s `return` belongs to the innermost **function**.
- There is no `for` statement. For bounded loops and iteration without reassignment, use `range(...)`, `n.times { ... }`, `each`, `each_with_index`, `map`, `map_with_index`, `reduce`, and `select`. `while` remains for special cases such as waiting on external side effects.

```ruby
rows = col("sales").where("paid", "==", true).order_by("sold_at").get()
rows.sum { |row| row.amount }   # Total sales amount
rows.sum(100) { |row| row.amount }   # Include an opening balance
```

`group_by` evaluates its required one-parameter block once per item. The key must be a string. Other types raise an error. An empty Array returns an empty Map without calling the block. The source Array is unchanged. Each item consumes one loop iteration, and the resulting Map, including group keys and nested Arrays, is subject to the usual value size and depth limits (§13).

```ruby
rows = col("sales").where("paid", "==", true).order_by("sold_at").get()
by_team = rows.group_by { |row| row.team }
by_team.keys()   # Team names in sorted order
by_team["west"].map { |row| row.amount }   # Sales amounts in sold_at order
```

`tally` accepts only strings because Map keys are strings. It rejects other values without conversion and accepts no arguments, keywords, or block. It leaves the source unchanged and counts directly into the result Map without retaining group Arrays. Each input item consumes one loop iteration. Value limits apply (§13).

```ruby
statuses = ["paid", "new", "paid"]
statuses.tally   # {new: 1, paid: 2}
```

`map.each`, `map.map`, `map.select`, and `map.reject` take a two-parameter block. `map.transform_values` takes a one-parameter block. These methods require a block, check its parameters even on an empty Map, and accept no positional or keyword arguments. They visit each entry in sorted key order without building a separate Array of keys or pairs. Each visit consumes one loop iteration. An error or `return` stops iteration immediately. `map` and `transform_values` charge each result against the value node and byte budgets, including output keys for `transform_values`. Value depth limits also apply (§13). Bare `m.map`, `m.each`, `m.select`, `m.reject`, and `m.transform_values` read Map fields.

```ruby
rows = col("sales").where("paid", "==", true).get()
totals = rows.group_by { |row| row.team }.transform_values { |group|
    group.sum { |row| row.amount }
}
totals.each { |team, total| puts("#{team}: #{total}") }
report = totals.map { |team, total| {team:, total:} }
```

### Predicates

An identifier may end in a single `?`. After a dot, that suffix always means a method call, even on a Map. Write `m["empty?"]` to read a key with that name. Ordinary field names such as `m.empty` still read a key.

```ruby
fn active?(row) {
  if row.nil? { return false }
  row.key?("enabled") && row.enabled == true
}
rows = [{enabled: true}, {enabled: false}, nil]
rows.select { |row| active?(row) }   # => [{enabled: true}]
```

| Predicate | Result |
| --- | --- |
| `value.nil?` | True only for `nil`, including a missing field. |
| `value.empty?` | True for an empty Array, Map, Str, or Bytes. A space is a character. |
| `map.key?(key)` | Same as `has_key(key)`. A key with a `nil` value is present. |
| `array.include?(item)`, `str.include?(substring)` | Same as `contains` on that receiver. |
| `str.start_with?(prefix)`, `str.end_with?(suffix)` | Same as `starts_with` and `ends_with`, with one string argument. |

### Methods and Immutability

Use `compact` when `false` is data. For instance, `[false, nil, 0].compact` returns `[false, 0]`. A `filter_map` block returning those same values keeps only `0`. On a Map, use parentheses because `m.compact` reads the field named `compact`.

```ruby
set("items/a", {name: "Original", active: true})
input = {active: false}
changes = {name: input.name, active: input.active}.compact()
update("items/a", changes)  # Keeps the name and sets active to false
```

Use `to_h()` to index query rows by a computed string. Values keep their original types, so `m.entries().to_h() == m` also works for Maps containing timestamps, document references, and bytes.

```ruby
rows = col("orders").get()
by_path = rows.map { |row| [row["__name__"], row] }.to_h()
by_path["orders/a"]
```

Object methods return a **modified copy**. The receiver is unchanged.

```ruby
t1 = timestamp(100)
t2 = t1.add_seconds(10)   # t1 remains 100
```

### Control Flow

```ruby
if cond { ... } else if cond { ... } else { ... }   # else / else if are optional; else if may be repeated
while cond { ... }
try { ... } rescue |err| { ... }                    # err binding is optional; returns last evaluated value
```

Blocks always use `{ ... }`. `if`, `while`, and `try / rescue` are expressions that return the last evaluated value (`while` returns nil if it never runs). An `else`, `else if`, or `rescue` clause may start on the line after the preceding block (§2). The rescue body may start on a new line after `rescue`, `rescue |err|`, or `rescue ||`. Line breaks are also allowed inside the parameter pipes.

An expression statement, assignment, or value-carrying `return` can have one same-line modifier `if`. It evaluates the condition once, before the statement; a false or nil condition skips the statement and yields nil. It uses the same scope, return propagation, and budgets as prefix `if`. Its condition accepts ordinary calls, including calls with blocks, because no body follows:

```ruby
fn total(rows) { return 0 if rows.empty?; rows.sum }
puts "ready" if [1, 2].any { |n| n > 0 }
answer = 42 if true
answer                                             # 42; no new scope
fn stop(done) { return nil if done; 7 }             # explicit nil for a guarded empty return
return if true { 7 } else { 0 }                    # prefix if remains the return value: 7
```

Newlines and semicolons end the statement before a following `if`. Modifier `if` cannot be repeated, attached to named function definitions, or placed inside arbitrary expressions such as `len(7 if true)`; use prefix `if` for an expression value.

A method call inside a prefix `if` / `while` **condition cannot have a block**, to distinguish it from the body `{ ... }`. Conditions such as `if m.active { ... }` and `if f() { ... }` are valid, but calls with blocks such as `rows.each { ... }` must be written as statements. The restriction does not apply inside parentheses, argument lists, index expressions, or array / map literals: a `{ ... }` there can never be the body of the enclosing `if` / `while`, so `if ([1].any { |x| x > 0 }) { 1 }` and `if f([1].map { |x| x }) { 1 }` parse.

`try { ... } rescue |err| { ... }` evaluates the `try` body. If an error occurs (such as from `raise(message)` or a backend failure like updating a missing document), the error is caught and `err` is bound to a Map with three keys:

- `err.kind` — `"Runtime"` or `"Backend"`. `Runtime` covers script-raised errors (`raise(..)`), bad arguments to builtins (including Auth email/password and Storage path validation), and unavailable services; `Backend` covers errors that reached a backend adapter.
- `err.message` — human-readable message string, without the position.
- `err.code` — a service-specific code so scripts can branch without parsing `message`. Set to `"auth/<kind>"` (e.g. `"auth/user-not-found"`, `"auth/invalid-email"`, `"auth/invalid-credentials"`), `"storage/<kind>"` (e.g. `"storage/not-found"`, `"storage/invalid-path"`, `"storage/permission-denied"`), `"capability/<service>-unavailable"` when a service is disabled, or `nil` for user-raised and other generic errors.
Budget exceeded errors (step, wall-clock, call depth, memory limits) are uncatchable to prevent scripts from bypassing resource controls.
When an error is rescued inside a `batch` or `transaction`, Firestore writes staged within the failing `try` block are discarded (rolled back from the batch/transaction's pending write buffer) while preserving any writes staged prior to entering `try`, allowing the enclosing batch or transaction to continue. Unstaged external side effects (such as `File.write`) are not rolled back.

### Built-in Output and Error Handling

`puts(v, ...)` prints each value on its own line using `to_s` and returns nil. A value whose `to_s` would exceed `max_string_bytes` fails with `string size limit exceeded (max N)` and is not printed, not even in part; the values before it are. `to_s` prints Str without quotes and all other values in `inspect` form. `inspect` is Ruby-like: `[1, "x"]`, `{"a" => 1}`, `nil`, and `"str"` (Str is double-quoted; Map keys are sorted). Bytes are shown as hex, up to the first 32 bytes, as `Bytes(00ff)`. Longer values use `Bytes(<first 32 bytes>, <omitted byte count> more bytes)`; Bytes are not decoded as Unicode. The final `fl` result prints as `=> <inspect>` (top-level Str values are quoted too). The CLI and both REPL modes format each result with the same `inspect` limit as `RuntimeLimits::max_string_bytes`; if its representation would exceed that limit, they report `string size limit exceeded (max N)` on stderr and do not write the result. A `--quiet` CLI run skips final-result formatting entirely. Interpolation (`#{expression}`) embeds `to_s` output, so Bytes use the same bounded `Bytes(...)` representation. **`inspect` output is not round-trippable through the lexer:** it may escape control characters as `\u{HHHH}`, and the lexer has no `\u{...}` escape, so you cannot paste `inspect` output back into a script and get the same value. Use it for display and debugging, not serialization — see `JSON.generate` / `JSON.parse` in §17.2 for a round-trip format.

`raise(message)` raises a runtime error with the given message string (or value converted to string) causing `fl` to exit with status 1 when uncaught.

## 6. Firestore API

There is no lowercase `firestore` object instance to instantiate. All operations are provided as **global functions** and as methods on the `Firestore` module (`Firestore.get(...)`, etc.).

Arguments that accept a document path (the `target` argument below) accept either a path string (`"users/1"`) or the result of `doc(...)`.

**Path validation:** Document paths must contain an **even** number of non-empty segments; collection paths must contain an **odd** number (for example, `"users/1"` and `"teams/t1/members"`). A document path may contain at most **100 collection/document pairs** (200 segments); a collection path may add one collection ID below such a parent document (201 segments). Longer paths error with `Key path is too long. Cannot exceed 100 elements.` Every segment must be a valid Firestore document / collection ID: at most **1,500 UTF-8 bytes**, no `/`, not exactly `.` or `..`, and not matching the reserved `__.*__` pattern. The Datastore numeric-ID form `__id[0-9]+__` is allowed as an existing reference. The `id` in `col_group(id)` and `col(...).doc(id)` has the same constraints. Violations (wrong parity, empty segments, leading/trailing `/`, or invalid IDs) error when `doc()`, `col()`, `col_group()`, `get()`, `set()`, `create()`, `update()`, or `delete()` is called; in-memory and emulator backends return the same error.

| Function | Return value | Description |
|------|--------|------|
| `doc(path)` | DocRef | Creates a document reference |
| `col(path)` | CollectionRef | Creates a collection reference; accepts paths such as `"users"` or `"teams/t1/members"` (a subcollection) |
| `col_group(id)` | CollectionGroupRef | Reference spanning collections with the same name |
| `get(target)` | Map / Nil | Gets a document. Returns **nil if it does not exist** (not an error). |
| `set(target, data_map)` | Nil | Writes (replaces) the whole document. Keys are literal field names, so a key containing `.` is stored unchanged. |
| `set(target, data_map, merge_bool)` / `set(target, data_map, merge: true)` | Nil | With `merge=true`, merges fields. Keys are interpreted as **field paths** separated by `.`, as with `update`, and nested plain `Map` values are expanded to leaf field paths so sibling fields are preserved (see §6). |
| `create(target, data_map)` / `Firestore.create(target, data_map)` | Nil | Creates a document only if it is absent. An existing document, including an empty one, causes an error without changing it. Accepts a path string or `DocRef`, with the same literal field names, validation and transforms as replacement `set`. |
| `update(target, data_map)` | Nil | Updates fields. Errors if the **document does not exist** (does not create it). Keys are interpreted as **field paths** separated by `.`, and update nested fields (intermediate Maps are created as needed; an intermediate value that is not a Map is an error). Each path segment must be a simple Firestore field path (`[A-Za-z_][A-Za-z0-9_]*`); backtick escaping is unsupported. |
| `delete(target)` | Nil | Deletes a document; does not error if it is missing. |
| `array(...)` | Array | Equivalent to an `[...]` literal |
| `bytes(str)` / `bytes(int_array)` | Bytes | Creates an immutable byte sequence from a string's UTF-8 bytes or an array of Int values in `0..=255`. Exactly one argument is required. |
| `array_union(array)` | Sentinel | Adds values to an array field (duplicates are not added) |
| `array_remove(array)` | Sentinel | Removes values from an array field |
| `server_timestamp()` | Sentinel | Resolves to server time when written. All sentinels in one ordinary write or one batch / transaction commit use the same request time. |
| `delete_field()` | Sentinel | Deletes a field in `update` / merge `set`. Specifying a missing field is a no-op. |
| `increment(n)` | Sentinel | Adds `n` (Int) to a numeric field. If the field is missing or not numeric, sets it to `n`. Positive and negative overflow saturate at `i64::MAX` / `i64::MIN`, matching Firestore. |
| `batch { ... }` | Block value | See §8 |
| `transaction { ... }` | Block value | See §8 |

`create` takes exactly two arguments and accepts no keywords or block. The emulator checks for absence as part of the write. A conflict reports `document already exists: <path>` at the write or enclosing block. If the server rejects a commit with multiple create targets, the error lists those targets.

A batch or transaction evaluates writes to the same document in order. Two creates, a set followed by a create, or a delete followed by an update fail and roll back the entire block. After a delete, you can create the document again and then update it.

```ruby
create("users/alice", {name: "Alice", visits: increment(1)})
Firestore.create(doc("users/bob"), {name: "Bob"})
```

Values allowed in `data_map`: Int / Str / Bool / Nil / Array / Map / Timestamp / Bytes / `DocRef`, plus the five sentinels as direct field values. `DocRef` fields are stored natively on both backends: in-memory holds the `DocRef` directly and the emulator encodes it as a Firestore `ReferenceValue` under the backend's project and default database, so `get -> set` of a document that holds a reference round-trips without translation.

`set` / `create` / `update` validate the data map, keys and values, before the write is staged or sent. So the error is a `Runtime` error at the position of that call, inside a batch / transaction too, where it can be rescued; otherwise nothing is committed. Validation rejects values Firestore cannot store (`Func`, queries, `Opaque`). It also enforces Firestore's **size, nesting-depth, path-length, and timestamp-range** limits below. A backend only gets writes that passed, so the result and the message are the same with the in-memory and the emulator one. Firestore constraints:

- An `Array` cannot directly contain another `Array` (`[[1]]` reports `Nested arrays are not allowed`). Indirect nesting through a Map is allowed (`Array -> Map -> Array`), for example `{rows: [{values: [1, 2]}]}.
- Map / document field names cannot be empty or match Firestore's reserved pattern `__.*__`. Check empty and reserved names at every Map nesting level (errors: `The property.name is the empty string.` / `field name <name> is reserved`). Field names are limited to 1,500 UTF-8 bytes.
- In field paths for `update` / merge `set`, apply the same name restrictions to each simple field-name segment (`__name__` and other reserved names are disallowed). A field path may contain at most **20** segments (Firestore's limit); 21 or more is rejected with the same positioned error on both backends (`invalid field path: ... (field path must have at most 20 segments)`).
- **Value size:** a single `Str` / `Bytes` value may be at most **1,048,487 UTF-8 bytes**. Longer values fail before either backend runs: `The value of property "<field path>" is longer than 1048487 bytes.`
- **Document size:** one entity/document may be at most **1,048,576 bytes** (1 MiB). The validator counts the UTF-8 bytes of field names plus the recursive byte size of values: `Str` / `Bytes` use their length, `Int` / `Timestamp` / `Increment` / `ServerTimestamp` count as 8, `Bool` as 1, `Nil` as 0, `Map` as its children's names and values, `Array` as its elements, and `DocRef` as its path length. Exceeding it fails with `maximum entity size is 1048576 bytes`. Firestore's server-side check additionally counts document-name and encoding overhead, so an input at this documented boundary can still be rejected by the emulator; the shared validator applies the documented name-plus-value budget identically on both backends. The in-memory backend also checks the merged document after `update` / merge `set`, so an update cannot grow a stored document past the limit.
- **Map nesting:** nested `Map`s may be at most **20 levels** deep. A `Map` directly under a top-level field is level 1 and `Array`s do not add a level; the 21st level fails with `Property <top-level field> contains an invalid nested entity.` Keys of `update` / merge `set` are field paths, so a value at `"p.q"` starts at level 2 (the number of path segments) rather than level 1; a dotted key cannot be used to bypass the limit. In-memory additionally re-checks the whole merged document after `update` / merge `set` as defense in depth. This matches the emulator's `invalid nested entity` boundary: a local emulator probe accepts 20 levels and rejects 21 and 25 with exactly this message.
- **Timestamp range:** a `Timestamp` must be between `0001-01-01T00:00:00Z` and `9999-12-31T23:59:59Z` (Unix seconds `-62,135,596,800` through `253,402,300,799`). `timestamp()` and `add_seconds` reject values outside this range with `timestamp out of range` (§9). The shared validator also rejects out-of-range timestamps supplied by a host application on write and in `where` filter values with `Timestamp seconds exceeds limit for field "<field path>".`
- **Query field paths:** a `where` / `order_by` field path must be **under 1,500 UTF-8 bytes** in its canonical wire spelling (including backticks for quoted segments), i.e. at most 1,499 bytes. The emulator rejects exactly 1,500 bytes even though its message says "longer than 1500 bytes"; the shared validator matches that boundary and reports `property path is longer than 1500 bytes.` `update` / merge `set` field paths share the same total-length limit (1,499 bytes maximum).

The five sentinels (ServerTimestamp / ArrayUnion / ArrayRemove / DeleteField / Increment) are valid only as **direct field values** in the `data_map` of `set` / `create` / `update`. They are invalid inside nested Maps / Arrays (error: `field transforms cannot be nested`). `delete_field()` is valid only with `update` and merge `set`. Both `create` and replacement `set` reject it.

In `create` and **replacement** `set` (`merge` is not set), `increment` / `array_union` / `array_remove` resolve against an **empty** base rather than the previously stored document. Firestore's wire protocol extracts transforms into `update_transforms` and applies them to the already-replaced document, which no longer has the fields named in the write, so `set("a/1", {n: increment(5)})` lands `{n: 5}` even when `a/1` already held `{n: 100}`. `update` and merge `set` keep their accumulating semantics (increment adds to the stored value, `array_union` appends only missing elements).

In **merge** `set` (`merge: true`), a nested plain `Map` value is expanded to **leaf field paths** so sibling fields survive, matching the Firebase SDK's `set(..., {merge: true})` (#405). Given `set("a/1", {p: {x: 1, y: 2}}); set("a/1", {p: {x: 9}}, merge: true)`, the stored document is `{p: {x: 9, y: 2}}` — not `{p: {x: 9}}`. Each nested child key must be a simple field name (`[A-Za-z_][A-Za-z0-9_]*`); other keys are rejected with the same error as in `update`. An **empty** `Map` is treated as a leaf and replaces the entire subtree (`set("a/1", {p: {}}, merge: true)` sets `p` to `{}`). `update` keeps its existing semantics: nested `Map` values in an `update` are written as-is (callers who need field-path semantics must spell out the dotted key themselves, e.g. `update("a/1", {"p.x": 9})`).

`server_timestamp()` uses the commit request time. Each ordinary `set` / `create` / `update` is one write request; `batch` / `transaction` each use one commit request. **All `ServerTimestamp` sentinels in one request resolve to the same Timestamp.** Separate ordinary writes are separate requests and need not have the same Timestamp. This matches the Firestore emulator `REQUEST_TIME` transform and differs from `now()`, which returns the current time on each call. Reading a field written with `server_timestamp()` drops the sub-second part (§9).

```ruby
set(doc("users/1"), {name: "alice", age: 20})
set("users/1", {age: 21}, true)                       # merge
update("users/1", {tags: array_union(["a"])})
update("users/1", {"profile.name": "b"})              # Nested update using a dot-separated field path
```

Keys in `update` and merge `set` are field paths, so `{"profile.name": "b"}` updates `name` inside the `profile` Map; in-memory and emulator behave the same. Each segment must be a simple field path (`[A-Za-z_][A-Za-z0-9_]*`); backtick-escaped `` `a.b` ``, empty segments, and punctuation are errors. A field path may contain at most **20** segments, matching Firestore; 21 or more is a positioned error before either backend nests the path, so even a 20,000-segment path cannot exhaust the native stack. **This validation also applies to keys containing sentinels such as `array_union`.** Duplicate or overlapping paths within deletion/ordinary-value masks are rejected before sending to the backend. Overlap with transforms and ancestor/descendant operation order are allowed as specified. In replacement `set` and `create`, keys such as `{"a.b": 1}` are stored literally. A sentinel on a non-simple key also resolves against that literal key; both backends behave the same. The emulator uses Firestore's quoted field-path representation and escapes backslashes and backticks accordingly.

An intermediate field-path segment that exists but is not a Map is an error (`cannot update field path: field "a" is not a map`), never an implicit replacement of the scalar parent with a Map. Firestore itself would replace the parent, so the emulator adapter reads the target document before applying an `update` / merge `set` / `delete_field()` that uses a dotted field path and rejects the write before the commit. That adds at most one read RPC per affected document per ordinary write or batch / transaction commit; inside a `transaction` the read uses the transaction snapshot. If the target document does not exist, `update` errors (`document not found: <path>`) and merge `set` treats it as empty, exactly as in-memory.

## 7. Queries

```ruby
col("users").where("age", ">=", 20).where("active", "==", true).order_by("age", "desc").limit(10).get()
col_group("members").where("active", "==", true).get()
col("users").get()          # All direct child documents
col("users").limit(10).offset(5).get()
col("users").order_by("age", "desc").first()  # Oldest user, or nil
col("users").where("age", ">=", 20).count()   # Number of matches
col("users").doc("1")       # Equivalent to doc("users/1")
```

- `where(field, op, value)` — `op` must be one of `==`, `!=`, `>`, `>=`, `<`, `<=`, `in`, `not-in`, `array_contains`, or `array_contains_any`. Multiple `where` clauses are combined with AND.
  - `where` checks its arguments when it is called, also if the query never runs, and so does `order_by`. An unsupported operator errors with `unsupported query op: ...`.
  - `==` performs structural comparison on any values that a document can have (Bytes compare all bytes). `>`, `>=`, `<`, and `<=` compare only pairs of the **same type among Int / Str / Bool / Timestamp / Bytes**: Int numerically, Str lexicographically, Bool with `false < true`, Timestamp by seconds, and Bytes by unsigned-byte lexicographic order. Mixed types, Nil, Array, and Map do not match ordered comparisons (Array / Map have no ordering for `where`, even against the same type). Missing fields do not match.
  - `!=` matches when the field exists and its value is structurally different. A missing field does not match. Values of different types are considered unequal. The emulator backend evaluates `!=` client-side instead of filtering through the server RPC, to keep behavior consistent for Double vs. Int comparisons and Opaque values.
  - `in` / `not-in` — `value` must be an Array with at most 30 elements for `in` and at most 10 for `not-in`. `in` matches if the field equals any element. `not-in` matches if the field exists and equals none of the elements (per Firestore, `not-in` matches nothing if the comparison array contains `nil`). An empty `in` array matches nothing; an empty `not-in` array matches every document whose field is there and not `nil`. A non-Array value is an error.
  - `array_contains` matches when the field is an Array containing `value`. `array_contains_any` requires an Array `value` with at most 30 elements and matches when the field Array shares at least one element with it (an empty array matches nothing). A non-Array value is an error.
  - **Only `==` finds `nil`**, as in Firestore. A field with the value `nil` matches `== nil` and no other filter, so `!= 1` and `not-in [1]` leave it out, and `in [nil]` finds nothing. `array_contains` and `array_contains_any` do not find a `nil` in an array either.
  - **String filter size limit:** As in Firestore, string values used by `where` must be **under 1,500 UTF-8 bytes**, including array elements for `in` etc., `array_contains` elements, and values nested in Maps / Arrays. A filter value of 1,500 bytes or more is an error: `value for {field} is too large to be used in a query`. Stored values stay within the §6 per-value cap of 1,048,487 bytes. For valid filters (< 1,500 bytes), the first difference from a stored value is always within the filter length, so full comparison produces the same result as Firestore.
  - A `DocRef` such as `doc("users/1")` may be used as a `where` value for queries on reference fields in the same database, including `==`, `in`, and `array_contains`, and as a document field value (§6). The emulator backend encodes it as a full resource name in the same project and database in both write and filter values; nested Array / Map values are encoded recursively by the same rule. The shared matcher makes the final decision on server-filtered candidates after normalizing references to relative paths.
  - `__name__` equality and range filters require a single document path string or `doc()` reference. `in` and `not-in` require a flat Array of these values, with the same empty-array behavior and element limits described above. Arrays for scalar comparisons and nested Arrays for membership comparisons are rejected when `where` is called. Accepted paths and references are normalized to the same relative path as the query-result `__name__` field. `==` / `!=` / `in` / `not-in` compare paths for equality. `>`, `>=`, `<`, `<=` compare the relative document path lexicographically, matching the order `order_by("__name__")` produces; `where("__name__", ">", "a/1")` with `limit` is the supported form of keyset pagination (cursors are out of scope; §14). `array_contains` and `array_contains_any` are rejected (`array_contains filter is not supported on __name__`) since `__name__` is a reference, not an array.
  - The emulator may use Firestore server filters only to narrow the candidate set. The final `where` decision is always made client-side by the same implementation used in-memory. Firestore type ordering for comparisons between different types therefore does not affect flare results; in-memory and emulator return the same results.
  - Documents without the field do not match, including for `!=` / `not-in`.
- `order_by(field, dir = "asc")` — `dir` is optional and defaults to `"asc"`. When provided, `dir` must be `"asc"` or `"desc"`; other values error when called. Multiple clauses are applied in order. Documents missing the field are excluded (`__name__` exists on every document). Ties are broken by lexicographic order of the flare-relative document path. Values of the same type use the `where` ordering (Int numeric, Str lexicographic, Bool `false < true`, Timestamp by seconds, Bytes by unsigned-byte lexicographic order), with two additions beyond the `where` set: `DocRef` compares by the stored relative path lexicographically, and `Map` compares its entries in sorted-key order, pairing them and comparing key then value with the same order, with a prefix of equal entries ordered by entry count. Different types sort as Nil < Bool < Int < Timestamp < Str < Bytes < DocRef < Array < Map < other, identically for both backends. Both `sort()` on an Array and `order_by` share one comparator, so `[{a: 2}, {a: 1}].sort()` and `[doc("a/z"), doc("a/b")].sort()` return ascending order. Ordering uses the shared comparator after retrieval, so server composite-index constraints do not apply.

- `limit(n)` — Maximum result count. The last value wins if specified more than once. `n` must be non-negative; a negative value errors (`limit must be >= 0`). `limit(0)` returns `[]` without scanning candidates on both backends, so a zero limit is always allowed even when `max_query_results` is `0` or the collection is larger than the budget. `count()` is not affected: it ignores the limit and still counts every matching document under the budget.
- `offset(n)` — Skips the first `n` results; the last value wins if specified more than once. `n` must be non-negative; a negative value errors (`offset must be >= 0`). An offset larger than the result count returns an empty result.
- `get()` — Executes the query and returns `Array<Map>`. Each Map contains the **relative document path** (for example, `"users/1"`) under the `__name__` key.
- `first()` returns the first Map of the current page, including `__name__`, or `nil` for an empty page. It respects filters, ordering, offset, and `limit(0)`. It requests at most one row without changing the original query. The same candidate budget as `get()` applies.
- `count()` — Returns the number of matching documents as Int. Ignores `offset` and `limit`. `order_by` is Firestore's implicit existence filter: `count()` only counts documents that have every `order_by` field, matching unpaged `get().len()`. In-memory counts references to stored documents directly. The emulator uses a `COUNT(*)` aggregation query only when every `where` filter is server-safe and included in that query and no `order_by` is set; otherwise it counts candidates with the same local matcher as `get()`. An aggregation RPC that returns gRPC `UNIMPLEMENTED` also falls back to that local matcher. The caller receives all other errors, including permission errors, timeouts, and transport failures. A successful aggregation fetches no documents. The local fallback is subject to `max_query_results` with the same meaning as `get()`: the budget is charged on every candidate that matched the `where` filters, before the `order_by` existence filter is applied, and it stops as soon as more than the budget's filter-matching candidates have been seen (the emulator drops the query stream and the in-memory backend stops iterating references), so counting cannot fetch every payload of a large collection. Unpaged `get().len() == count()` therefore holds whenever both finish within budget; at the boundary the two either both succeed with the same value or both fail with the same budget error. `limit(0)` is the exception (§7, §13): it short-circuits to `[]` before any candidate is scanned and is never a budget violation, so a zero limit on `get()` is admitted even when `count()` on the same query exceeds the budget.
- **Deterministic order:** Without `order_by`, results are sorted lexicographically by flare-relative document path (`users/a` < `users/b`). With `order_by`, the ordering above applies. Apply `offset` before `limit`.
- **Query execution path:** In-memory `get()` orders references to candidates, then clones only fields included in the page. The emulator sends `__name__` ordering and page bounds to the server only when there is no `order_by`, no range-comparison filter, and offset/limit fit in protobuf i32. Other `get()` calls use a safe fallback that returns candidates and retrieves document payloads outside the page; when a finite query-result budget is configured, both backends use a bounded path that stops at `max + 1` matching candidates instead. `count()` uses the same bound on its local fallback.
- Queries on `col()` include **direct child documents only**. `col_group(id)` selects documents whose immediate parent collection has the given ID, at any depth. For example, `col_group("items")` selects `teams/a/items/b` and excludes `teams/a/items/b/notes/c`.
- Query **construction** (`.where()` / `.order_by()` / `.offset()` / `.limit()`) is allowed inside `batch` / `transaction`. Query **execution** (`.get()` / `.first()` / `.count()`) is not.
- Cursors such as `start_after` are unsupported (§14). Use `order_by` + `offset` + `limit` for pagination.

## 8. Batch / Transaction

Both forms require a `{ ... }` block and return its final value. The block runs in a **lexical child scope**: it can read variables from the calling (outer) scope, but assigning to a visible outer name errors because variables are immutable. Variables and functions defined in the block are not visible outside it. The child scope is discarded on success and on runtime or backend errors, so the same Runtime can execute another `batch` or `transaction` after a failure. A `return` inside the block commits or rolls back writes before propagating to the enclosing function. It does not produce a value for a binding such as `x = batch { ...; return }`, because the enclosing function exits immediately. Nested batch/transaction blocks are not allowed (errors: `nested batch is not allowed` / `nested transaction is not allowed`).

Staged writes wait in memory until the block ends. Meanwhile they count towards the in-memory backend limit (§13) on top of what is stored, whichever backend they are for, and a write that would exceed it fails where it is made.

### `batch`

- **Writes only:** stages `set` / `create` / `update` / `delete`. `get` and query execution error.
- On success, applies all writes **atomically**.
- On runtime or backend failure, **no writes are applied**; partial writes are not possible.

Use `each_slice` to commit writes in separate batches:

```ruby
rows = [{id: "a", n: 1}, {id: "b", n: 2}, {id: "c", n: 3}]
rows.each_slice(2) { |chunk|
  batch {
    chunk.each { |row| set("items/#{row.id}", {n: row.n}) }
  }
}
col("items").order_by("n").get().map { |row| row.n }  # => [1, 2, 3]
```

Each batch commits independently. If a later slice fails inside its batch, that batch rolls back and iteration stops; already committed batches remain. The inner `each` also consumes one loop iteration per row.

### `transaction`

- Supports `get` / `set` / `create` / `update` / `delete`.
- `get` may be called any number of times **before the first write is staged**, including repeated reads of one document or reads of multiple documents. Reads use the snapshot from the start of the transaction (the emulator uses reads with a transaction ID).
- The emulator adapter may perform an additional snapshot read to validate dotted write paths (§6). It is internal to the backend and is not a script-visible `get`, so it does not affect the staged-write rule above.
- **Calling `get` after the first write errors** (`get is not allowed after the first write in a transaction`).
- Query execution is not allowed.
- **Single attempt:** no automatic retries.
- On runtime or backend failure, no writes are applied.

```ruby
transaction {
  v = get("users/1")
  set("users/1", {visits: 1})
}
```

## 9. Timestamp API

A Timestamp holds whole seconds. Firestore stores fractions of a second, for example for `server_timestamp()`, and reading such a field drops the fraction. Writing the value back stores the whole second, so `update` only the fields that change if the exact time matters to other clients.

| Expression | Description |
|----|------|
| `now()` | Current Timestamp (Unix seconds) |
| `timestamp(1700000000)` | Creates a Timestamp from Unix seconds. Values outside the year 0001..=9999 range error with `timestamp out of range`. |
| `timestamp("2026-02-01T00:00:00+09:00")` | Creates a Timestamp from an RFC3339 string. Offsets may be `Z` or `±HH:MM`; fractional seconds are unsupported. The second field `60` (leap seconds) is rejected with `invalid RFC3339 timestamp`; Timestamp has no representation for leap seconds. An instant outside year 0001..=9999 in UTC errors with `timestamp out of range`, like the Int form. |
| `ts.to_unix()` | Returns an Int (Unix seconds) |
| `ts.to_rfc3339()` | Returns an RFC3339 string in UTC (`+00:00`) |
| `ts.iso8601()` | Alias for `to_rfc3339()`; returns the same UTC string, including `+00:00` |
| `ts.year()` | Returns the UTC calendar year as an Int (`1..=9999`) |
| `ts.month()` | Returns the UTC calendar month as an Int (`1..=12`) |
| `ts.day()` | Returns the UTC day of the month as an Int (`1..=31`) |
| `ts.add_seconds(n)` | Returns a **new** Timestamp `n` seconds later. The i64 addition errors with `integer overflow`; a result outside year 0001..=9999 errors with `timestamp out of range`. |
| `t1 > t2` / `<` / `>=` / `<=` / `==` / `!=` | Compares Timestamps by seconds |
| `t2 - t1` | Returns the difference in seconds as an Int. Out-of-range values error with `integer overflow`. |

`to_unix`, `to_rfc3339`, `iso8601`, `year`, `month`, and `day` take no arguments or blocks. `add_seconds` takes exactly one positional Int and no block. None accepts keyword arguments. Empty parentheses may be omitted. Calendar fields always use UTC, regardless of the input offset.

```ruby
t = timestamp("2026-02-01T00:00:00+09:00")
[t.year, t.month, t.day]   # => [2026, 1, 31]
t.iso8601()               # => "2026-01-31T15:00:00+00:00"

rows = [{created_at: t, amount: 20}, {created_at: t.add_seconds(60), amount: 30}]
by_day = rows.group_by { |row| "#{row.created_at.year}-#{row.created_at.month}-#{row.created_at.day}" }
by_day["2026-1-31"].sum { |row| row.amount }   # => 50
by_month = rows.group_by { |row| "#{row.created_at.year}-#{row.created_at.month}" }
by_month["2026-1"].len()   # => 2
```

## 10. CLI (`fl`)

```
usage: fl [--backend in-memory|emulator] [--storage-backend auto|in-memory|emulator] [--auth-backend in-memory|emulator] [budget options] [--check] [--stats] [--quiet|-q] [--repl|-i] [--no-history] [--history-file <path>] [--arg <text>]... [-e <script>]... [--] [<script-file> | -]
```

- Builds with the `emulator` feature accept `--emulator-timeout-ms <ms>` (alias `--timeout-ms`) after `--auth-backend`, and their usage line shows it. Builds without the feature omit it from the usage line.
- Repeat `--arg <text>` to supply `IO.args()` with strings in input order, in file, stdin, inline, or REPL mode. Empty text, whitespace, numeric-looking text, Unicode, and leading hyphens are preserved. The next word is always its value, even `--` or `--help`; a missing value or invalid UTF-8 is a CLI error. After a standalone `--`, every word remains a script operand, including `--arg`. Script-source selection and rejection of multiple sources are unchanged. `--check` accepts these flags without evaluating `IO.args()`.
- Specify a script source: a file path, `-` (stdin), `-e <script>` (inline script; repeated values are joined with newlines), or `--repl` / `-i` (interactive REPL). `--` ends option parsing: every following word is a script operand, so a dash-prefixed file name can be passed as `fl -- -dash.fl`; a lone `-` after `--` still means stdin. When run without arguments, `fl` launches the REPL if connected to an interactive terminal (TTY), or reads from stdin if piped. Combining `--repl` / `-i` with a file, stdin, or `-e` is an error. `--help` / `-h` prints usage to stdout and exits 0. `--version` / `-V` prints `fl <version>` (with the suffix ` (emulator)` when built with the `emulator` feature) to stdout and exits 0. `--quiet` / `-q` suppresses every `=> <inspect>` result line so `puts` output can be consumed by downstream tools; this applies to script runs as well as to both REPL modes (piped stdin via `--repl` and the interactive TTY REPL). The flag order relative to `--repl` / `-i` does not matter. `puts` output, error messages, the interactive prompt, and exit codes are unchanged. Unknown options and unknown backends for either `--backend` or `--auth-backend` exit with an error.
  ```sh
  fl script.fl
  cargo run --features emulator --bin fl -- --backend emulator script.fl
  echo 'get("users/1")' | cargo run --features emulator --bin fl -- --backend emulator -
  fl -e 'col("users").get().len()'
  fl -- -dash.fl   # dash-prefixed file name after option termination
  fl            # Starts interactive REPL on a terminal (TTY)
  fl --repl     # Explicitly starts interactive REPL
  ```
- `--check` checks syntax using the same lexer, parser, and parser limits as normal execution, without initializing backends or evaluating expressions. It accepts a file, stdin (`-` or piped input without an operand), and repeated `-e` arguments joined with newlines. `--` retains its usual operand behavior. Valid input produces no output and exits 0. Lexical or syntax errors print line and column positions to stderr and exit 1. Source-byte, token, parser-depth, and interpolation-depth limits apply, including `--unlimited` and explicit overrides. Backend and project configuration are not required or resolved. Variable resolution and runtime errors are outside its scope. Combining it with `--repl` / `-i`, or invoking it without a script source on a TTY, is an error.
  ```sh
  fl --check script.fl
  fl --check -e 'x = 1' -e 'puts(x)'
  echo 'puts("hello")' | fl --check -
  ```
- Interactive REPL features:
  - Evaluates inputs line-by-line or block-by-block and prints results as `=> <inspect representation>`.
  - The continuation prompt (`fl* `) appears for open delimiters, quoted strings, trailing operators and a `try` body awaiting `rescue`. A blank line or comment can separate `try` from `rescue`. Complete inputs run immediately. To continue a method chain, end the line with `.`. Keep `} else {` on one line. A mismatched closing delimiter ends the input and reports the error.
  - Maintains variables, functions, and service sessions (Firestore, Auth, Storage) across statements.
  - Enter `:help` to list commands, modules, and value types, or `:help Storage` to see the available module methods. `:help IO.File` lists the same methods as `:help File`. `:help Array`, `:help Str`, `:help Map`, `:help Bytes`, `:help Int`, `:help Timestamp`, `:help CollectionRef`, `:help CollectionGroupRef`, and `:help QueryRef` list each type's registered methods together with `nil?`, `to_s`, `inspect`, and `type_of`, sorted without duplicates. Only `CollectionRef` includes `doc`; all three query types include the query methods. Help accepts type names without evaluating expressions or bindings. Use `:vars` to print sorted global variable and function names without their values. Commands work at the start of a fresh input in both interactive and stream sessions. Their output stays visible with `--quiet`, for example `printf ':help Array\n' | fl --repl --quiet`.
  - Allows top-level variable re-assignment and function re-definition within the interactive session.
  - Line editing and persistent history via `rustyline` with Tab-completion for keywords, modules, builtins, and in-scope variables. Press Tab after `Storage.` or `IO.File.` to see the available methods. Typing `up` after `Storage.` and pressing Tab completes `Storage.upload`. Completion works within expressions and replaces only the method suffix.
  - After other receivers' `.` or `&.`, completion suggests the sorted, deduplicated union of registered value methods across all types. For example, `q.wh` suggests `where`, `q.co` includes `count`, `col("users").or` suggests `order_by`, and `[1, 2].ma` includes `map`. An empty suffix lists all value methods, and names ending in `?` such as `nil?` and `empty?` are supported. Completion does not evaluate the receiver, infer its type, or make RPC calls, so a suggested method may not apply to that receiver. Module completion remains limited to that module's methods, and completion without a dot retains the global candidates.
  - Command history is saved to `~/.fl_history` with `0600` permissions on Unix. Only an existing regular file or a new path is accepted; directories, symbolic links, and other special files are rejected with a `warning:` on stderr and the REPL continues without history. History load/save/permission failures are also reported as warnings instead of being ignored. The path can be configured with `--history-file <path>` or `FL_HISTORY_FILE`, and disabled with `--no-history` or `FL_NO_HISTORY=1`.
  - Calls with a password are automatically excluded from command history to prevent saving it in plain text. An input is left out if (1) `sign_in` or `sign_up` is in its text, in upper or lower case, with spaces, or as a part of a longer name, or (2) it called a function or method with such a name. The second rule catches functions such as `fn login(e, p) { Auth.sign_in(e, p) }` where the name does not appear on the call line. Both also cover calls that fail, for example because the module name is misspelled, the arguments do not match, or the Auth service is unavailable. A password assigned to a variable on its own line (for example `pw = "hunter22"`) is still recorded; clear it or restart the REPL if the session is going to be shared.
  - Safe exit with `exit`, `quit`, or `Ctrl+D`. `Ctrl+C` cancels the current multiline input. `Ctrl+D` during continuation discards that input and returns to the primary prompt.
- The stream REPL writes results to stdout and errors to stderr. EOF during continuation, including a pending `rescue`, reports `incomplete input at end of stream` without evaluating that input. Source size, token and parser limits still apply. After an error the next line starts a fresh input.
- Binaries using `--backend emulator` must be built with the `emulator` feature.
  If specified without the feature, the following message is printed and the program exits:
  `emulator backend requires the \`emulator\` Cargo feature; rebuild with --features emulator`
- With `--backend emulator` (when the `emulator` feature is enabled):
  - `FIRESTORE_EMULATOR_HOST` is **required**; missing values error immediately.
  - `--emulator-timeout-ms <ms>` (`--timeout-ms` alias) and `FIRESTORE_EMULATOR_TIMEOUT_MS` set the Firestore per-RPC deadline (flag > env > 30,000 ms default). They apply to Firestore only; Auth and Storage keep the shared 5,000 ms backend timeout.
- `--storage-backend` selects Storage: `auto` (default), `in-memory`, or `emulator`. `auto` uses the Storage emulator when `FIREBASE_STORAGE_EMULATOR_HOST` is set to a valid host, and otherwise uses in-memory. If the variable is set but the host is invalid, or the emulator cannot be reached, `auto` prints one `warning: storage emulator ...; using in-memory` line to stderr and falls back to in-memory instead of failing. Explicit `emulator` requires a valid `FIREBASE_STORAGE_EMULATOR_HOST` and fails otherwise.

- With `--auth-backend emulator`:
  - `FIREBASE_AUTH_EMULATOR_HOST` is **required**; missing values error immediately.
- The CLI resolves `FIREBASE_PROJECT_ID`, `GCLOUD_PROJECT`, and `FIRESTORE_PROJECT_ID` once. Repeated identical values are accepted; conflicting values are a configuration error. If none is set, the project is `flare-test`. This one project is passed to each selected emulator backend. `FIREBASE_STORAGE_BUCKET`, when set, overrides the Storage emulator's default `{project_id}.appspot.com` bucket.
- Auth emulator requests use a 5,000 ms operation timeout and `fake-api-key` by default. `FIREBASE_API_KEY` overrides the key. Rust callers can set `AuthEmulatorOptions` explicitly; that constructor does not read environment variables.
- The Firestore emulator client is a synchronous adapter that owns a Tokio runtime. Construct and call it from synchronous code, not inside an active Tokio runtime; async hosts should move construction and script execution into a blocking task when the backend types permit it. Auth and Storage use synchronous socket I/O and synchronous DNS lookup, so they block the thread that calls them.
- Firestore and Auth backends can be selected independently. If both use `emulator`, both emulators are connected to.
- Backend configuration is validated before reading stdin or a file, so an invalid configuration will not leave the CLI waiting for stdin.
- The result is printed as `=> <inspect representation>`.
- `--stats` prints a single line to stderr after a script runs, including runs that fail and runs with `--quiet`. The line starts with `stats` followed by space-separated `key=value` counters from `Runtime::usage()`. These include `steps`, `loop_iterations`, `max_call_depth`, `max_eval_depth`, `query_results`, `max_query_results`, `max_value_depth`, and `elapsed_us` (microseconds in the runtime, including parsing). The CLI rejects this option with `--check` or the REPL. Errors before the runtime starts produce no statistics.
- Errors print `error: <line>:<col>: <message>` to stderr and exit with status 1. Lex / parse errors use the offending token position. Runtime / backend / budget errors are positioned at the failing expression (for a budget limit detected between statements, the nearest enclosing expression; see §13); statement-level errors that are not attached to an expression (such as `cannot redefine builtin` or `reassignment is not allowed`) point at the start of that statement. When an error propagates out of one or more user function calls, each call adds an indented trace line `  in <fn> at <line>:<col>`, innermost first, whose position is the call expression. For example:
  ```
  $ fl -e 'fn f() { update("missing/x", {a: 1}) }
  f()'
  error: 1:10: document not found: missing/x
    in f at 2:1
  ```
  Errors without a position (such as violations of the single-expression rule inside interpolation) print `error: <message>`.
- When nobody reads the output any more, as in `fl script.fl | head -1`, the next write to it stops the script. `fl` then ends without a message and with status 0.

## 11. Auth API

Authentication is provided through global functions, like Firestore. The Auth backend is independent of the Firestore backend and defaults to in-memory; select the emulator with `--auth-backend emulator` or `AuthEmulator`.

The `Auth` module is an alias for the same handlers: `Auth.sign_up(email, password)`, `Auth.sign_in(email, password)`, `Auth.current_user()`, and `Auth.sign_out()`. The `Firestore` module exposes the Firestore global functions as methods, and `Storage` exposes the Storage global functions. Module values can be assigned or passed to functions; they contain no backend or credentials. Local variables and functions take precedence over module names.

Rust embedders can compose services with `Services::in_memory()`, `with_firestore`, `with_auth`, `with_storage`, and `with_project`, then create a runtime with `Runtime::from_services`. `Services::empty(project)` leaves every service unavailable. A call requiring an unavailable service returns a typed `CapabilityError` before evaluating its arguments. Reference builders and Firestore sentinels remain usable without a Firestore backend. A configured Auth backend with no signed-in user returns `nil` from `Auth.current_user()`.

| Function | Return value | Description |
|------|--------|------|
| `auth_sign_up(email, password)` | AuthSession | Creates and signs in a new email/password user. Errors if the user already exists. |
| `auth_sign_in(email, password)` | AuthSession | Signs in an existing user. |
| `auth_current_user()` | Map / Nil | Returns the current session user record, or `nil` if signed out. |
| `auth_sign_out()` | Nil | Discards the local session. Idempotent; does not error when already signed out. |

```ruby
session = auth_sign_up("mail@example.com", "password")
session.user["email"]   # => "mail@example.com"
auth_current_user()["uid"]
auth_sign_out()
auth_current_user()      # => nil
```

### AuthSession and Token Redaction

`auth_sign_up` / `auth_sign_in` return an AuthSession, a dedicated value that explicitly owns the user record and **ID / refresh tokens**. It is not a Map.

- Raw token strings are **never exposed to scripts**. They do not appear in `inspect`, `puts`, the final `fl` result, or `Debug` output. The display always has this form:
  ```
  AuthSession(user={"email" => "mail@example.com", "uid" => "...", ...}, id_token=<redacted>, refresh_token=<redacted>, expires_at=1769907600)
  ```
- Field access to a token returns a redacted projection (`<redacted:id_token>` / `<redacted:refresh_token>`). Scripts have no API to retrieve raw tokens.
- AuthSession values **cannot be written to documents**. If a `set` / `update` data map contains an AuthSession or token projection, it errors before reaching the backend. This prevents the in-memory backend from storing tokens.
- Raw tokens are held only in the Rust-side `AuthSession.id_token` / `refresh_token` (`AuthToken`) and can be retrieved explicitly with `AuthToken::expose()`. `Debug` / `Display` redact them.

### Session Lifetime and Sign-out

- A session has an ID token expiration (`expires_at`, Unix seconds), calculated from the emulator `expiresIn` response (accepted as either a string or number). Expired sessions make `auth_current_user()` return `nil`.
- `auth_sign_out()` discards the locally held session and tokens. It does **not revoke tokens on the server** (out of MVP scope). It is idempotent and does not error when already signed out.
- A new `auth_sign_up` / `auth_sign_in` replaces the existing session.
- Signing out does not delete the user. The in-memory backend keeps every user, with the password in plain text, until the backend itself is dropped, and there is no function to delete one. It is a test fake: do not give it real passwords. Its users count towards the in-memory backend limit (§13).

### Auth User Record Map Representation

`auth_current_user()` and `session.user` return the same user record as a Map. It contains the following keys (normalized from Auth emulator field names). The in-memory and emulator backends agree on this set: after `auth_sign_up` or `auth_sign_in`, both produce exactly `{uid, email, emailVerified, disabled}`, because the emulator's `signUp` / `signInWithPassword` responses carry only `localId` and `email` (plus tokens and `expiresIn`).

| Key | Type | Description |
|------|----|------|
| `uid` | Str | Firebase user ID (always present) |
| `email` | Str | Canonicalized (lowercase) email (always present) |
| `emailVerified` | Bool | Always present (`false` if unverified) |
| `disabled` | Bool | Always present (`false` when enabled) |

Password hashes and provider secrets are **not included**. Fields the emulator's sign-up / sign-in responses do not carry (`displayName`, `photoUrl`, `createdAt`, `lastLoginAt`, `providerId`) are therefore omitted; adding `accounts:lookup` to the Auth client is out of MVP scope.

### Typed Errors

Auth backend failures have typed categories that are consistent across in-memory and emulator backends. Scripts receive them as ordinary backend errors: `error: <line>:<col>: <message>`.

| Category | Example trigger |
|----------|-----------|
| `UserNotFound` | `auth_sign_in` with an unknown email (emulator `EMAIL_NOT_FOUND`) |
| `InvalidCredentials` | Password mismatch (`INVALID_PASSWORD` / `INVALID_LOGIN_CREDENTIALS`) |
| `UserAlreadyExists` | `auth_sign_up` with an existing email (`EMAIL_EXISTS`) |
| `InvalidEmail` | Invalid email format, or longer than 254 bytes (`INVALID_EMAIL`) |
| `WeakPassword` | Password shorter than six characters (`WEAK_PASSWORD`) |
| `PasswordTooLong` | Password longer than 4,096 characters |
| `Network` | Cannot connect to Auth emulator or timed out |
| `InvalidResponse` | Malformed emulator response or unknown error code |
| `Configuration` | Invalid host / project ID, or missing host |

Identity Toolkit error codes may include details after a colon (for example, `WEAK_PASSWORD : Password should be at least 6 characters`), so matching uses the leading code.

### Validation

- `auth_sign_up` / `auth_sign_in` validate that email and password are **strings** (email must include `@` and `.` and be at most 254 bytes long, password must be 6 to 4,096 characters long). Type and validation errors occur before reaching the backend.
- Emails are canonicalized (trimmed and lowercased) before lookup.
- `auth_current_user` / `auth_sign_out` take no arguments, keyword arguments, or blocks.
- Unknown keyword arguments, extra positional arguments, or a supplied block are errors.

## 12. Backends

The crate exposes the following `run_script*` entry points. Unless a `RuntimeLimits` argument is supplied, each uses the finite default budgets (§13).

| Entry point | Firestore | Storage | Auth | Budgets |
|------|------|------|------|------|
| `run_script(source)` | in-memory | in-memory | in-memory | default |
| `run_script_with_firestore(source, firestore)` | argument | in-memory | in-memory | default |
| `run_script_with_storage(source, storage)` | in-memory | argument | in-memory | default |
| `run_script_with_auth(source, auth)` | in-memory | in-memory | argument | default |
| `run_script_with_limits(source, limits)` | in-memory | in-memory | in-memory | explicit `RuntimeLimits` |
| `run_script_with_firestore_and_limits(source, firestore, limits)` | argument | in-memory | in-memory | explicit `RuntimeLimits` |
| `run_script_with_services(source, services)` | `Services` | `Services` | `Services` | default |
| `run_script_with_services_and_limits(source, services, limits)` | `Services` | `Services` | `Services` | explicit `RuntimeLimits` |
| `fl` CLI | `--backend` | `--storage-backend` | `--auth-backend` | defaults, `--max-*`, or `--unlimited` |

- "in-memory" means `InMemoryFirestore` / `InMemoryStorage` / `InMemoryAuth`; "argument" means the caller supplies that backend. The fixed-backend entry points (everything except `_with_services*`) use `StdIo` for IO. `run_script_with_services*` take a caller-composed `Services`, which also selects IO (`with_io`; `Services::empty` and `Services::sandboxed`, the in-memory backends without host file I/O for untrusted scripts, use `UnavailableIO`) and the project configuration (`with_project`).
- Scripts needing two or more non-default backends compose a `Services` and call `run_script_with_services` (or `run_script_with_services_and_limits`).
- Every `run_script*` function is available without Cargo features. Passing `FirestoreEmulator` or `AuthEmulator` requires the `emulator` feature; `StorageEmulator` is available without it. The `fl` CLI selects Firestore with `--backend emulator`, Storage with `--storage-backend`, and Auth with `--auth-backend emulator`.

### Build Features and Public API

- The default feature set enables `cli` (`default = ["cli"]`), providing the `fl` CLI and interactive REPL. Embedding `flare` without terminal control dependencies can use `default-features = false` for a minimal headless build. Neither build links gRPC dependencies.
- `flare::repl` and `ReplOptions` are available only with the `cli` feature.
- Enabling the `emulator` feature enables the Firestore and Auth emulator clients: `cargo build --features emulator`. The dependency-free Storage REST client is available without that feature.
- `Firestore`, `InMemoryFirestore`, `run_script`, and `run_script_with_firestore` are available without features, so consumers embedding a custom in-memory backend do not pull in the gRPC client.
- `FirestoreEmulator` and `AuthEmulator` are not exposed in builds without the feature. `StorageEmulator` remains available because the synchronous HTTP transport that it shares with `AuthEmulator` uses only the standard library.
- Future clients should also be split into service-specific feature groups, following the emulator pattern.

- Authenticated access to **production Firestore is unsupported** and out of scope.
- The runtime abstracts backends through the `Firestore` and `Auth` traits. Defaults are `InMemoryFirestore` and `InMemoryAuth`.
- The Firestore emulator backend calls the Firestore API through a gRPC client generated from the definitions in [googleapis](https://github.com/googleapis/googleapis). The database is fixed to `(default)`.
- No emulator client supports TLS. A host with `https://` is a configuration error.
- The Auth emulator backend calls the local Identity Toolkit REST API (`accounts:signUp` / `accounts:signInWithPassword`) over HTTP. It does not use the production Firebase SDK and cannot implicitly reach production credentials.
  - Public endpoints authenticate with an API key query (`?key=...`). **Do not send an OAuth2 `Authorization` header**: the emulator treats it as an Admin SDK call and does not issue tokens in sign-up responses.
  - Set `FIREBASE_API_KEY` to override the API key (default: the emulator convention `fake-api-key`).
- Both Firestore backends must have the same observable behavior (value round-trips, query ordering, and batch/transaction atomicity), including the §7 size / nesting / path / timestamp limits and query-result budget enforcement (`count()` stops at the same candidate count and `limit(0)` short-circuits to an empty page on both; §7, §13). Storage backends share path, metadata, content type, size, and not-found contracts. Auth backends share return-value and typed-error contracts.
- Storage backends implement the `Storage` trait. The in-memory backend stores `Vec<u8>`; the emulator calls the Firebase Storage REST API (`/v0/b/{bucket}/o`) over synchronous HTTP. The bucket defaults to `{project_id}.appspot.com` and can be overridden with `FIREBASE_STORAGE_BUCKET`. HTTP I/O is isolated in `StorageTransport`, allowing contract tests with a fake transport and no network.
- When emulator documents contain fields written using types outside flare (`double` / `reference` / `geo_point`), the emulator backend returns them as `Opaque` / `DocRef` (§3). `bytes` round-trip losslessly as `Bytes`. The in-memory backend cannot contain values of types outside flare.
- Local runs use `firestore.emulator.rules` (allowing reads and writes), referenced by `firebase.emulators.json`. `firestore.rules`, referenced by `firebase.json`, denies reads and writes to guard against accidental deployment to a remote project ([separating Firebase rules and preventing deployment](firebase-security.md)).

## 13. Execution Budgets and Trust Boundaries

`fl` accepts arbitrary script files. Malformed scripts, infinite recursion or loops, deep nesting, and huge query results must not exhaust the stack or hang indefinitely. The runtime has **finite execution budgets** by default and reports a normal positioned error (`error: <line>:<col>: ...`) when a budget is exceeded, rather than panicking.

Budgets reset for each `run` / `eval_program` call (they accumulate during that call).

| Budget | Default | Scope / notes |
|------|--------|-----------|
| Call depth | 32 | Nested calls (user functions and built-ins); limits recursion depth; `call depth limit exceeded` |
| Evaluation nesting depth | 160 | Active expression-evaluator frames: call arguments, receivers, literals, `if`/`while` bodies, operator chains, and other nested expression evaluation. Protects the native stack from deep expressions inside one call body; `evaluation nesting limit exceeded` |
| Native stack reserve | 512 KiB | Minimum free native stack before the parser or the evaluator goes one level deeper. Where the OS reports stack bounds (via `stacker`), the runtime checks the actual remaining stack at expression, call, and block entry; `native stack limit exceeded`. On targets where that query is unavailable, the evaluation-nesting budget is the fallback. Disabled by `unlimited` together with both recursion budgets. |
| Steps | 1,000,000 | Number of evaluated statements; `step limit exceeded` |
| Loop iterations | 100,000 | Iterations of `while` / `each` / `map`, shared across the run. The work of `sort` / `sort_by` / `uniq` / `flatten` does **not** count; it is bounded by the wall clock instead (see below); `loop iteration limit exceeded` |
| Wall-clock time | 5,000 ms | Time spent lexing, parsing, and evaluating; `wall-clock limit exceeded` |
| Parser depth | 32 | Nesting of parentheses, Map/Array literals, `else if` chains, `!` / `-`, and postfix / binary-operator chains (`1 + 1 + ...`, `m.a.a...`); `parser nesting limit exceeded` |
| Interpolation depth | 32 | Nested `"#{...}"` |
| Value nesting depth | 64 | Nesting of runtime `Value` arrays / maps; a query's `where` operands nest one level below the query. The root is depth 0, and the limit **includes that depth** (depth 64 is allowed; a child beyond it exceeds the limit). Childless values do not exceed the limit, so scalars and empty arrays/maps pass with a limit of 0. `value nesting limit exceeded`. The emulator `Value` ⇔ SDK codec uses the same recursion limit so deeply nested stored documents cannot exhaust the stack **before** runtime validation. |
| Value nodes | 100,000 | Total nodes in runtime `Value`s. The root counts as one, so a limit of 0 rejects even scalar results. A query counts as one node plus one per `order_by` entry, and each `where` operand counts its whole subtree. Nodes are counted **when children are added**, before a huge backend array is fully placed on the stack. Array and map literals, evaluated call argument tuples, `array(...)`, `map` / `map_with_index` results, and `sort_by` temporary keys charge accumulated nodes before each append; `bytes.to_array()` rejects an over-budget result before allocating it. `value node limit exceeded` |
| Value bytes | 64 MiB | Aggregate **content bytes** of one runtime `Value` tree: every string and byte sequence it holds (listed below the table). Container overhead is not counted. Charged incrementally as array/map literals and call arguments are constructed, so `array(b, b, ...)` stops at the budget instead of materializing gigabytes. `value byte limit exceeded` |
| Live binding bytes | 256 MiB | Aggregate content bytes, counted like value bytes, across every live variable binding. Charged when a name is bound (REPL reassignment replaces the previous value's share) and released when the enclosing scope ends. Only growth is refused, so a session left above a lowered limit can still rebind a name to something smaller. Bounds the total memory the stack of bindings can hold; without it a one-line `v = big_string` is unmetered after the value itself passes the per-tree budget. `live binding byte limit exceeded` |
| Live binding nodes | 1,000,000 | Aggregate node count across every live variable and parameter binding. Counts the same nodes as `max_value_nodes` (the root counts as one). Charged and refused like live binding bytes; ending a scope — including function and block frames and `batch` / `transaction` frames on success, error, and panic — releases its bindings. Bounds the total number of values held in bindings when content bytes are zero, such as many `range(99999)` arrays; `max_value_nodes` still bounds each single value tree. `live binding node limit exceeded` |
| String size | 10 MiB | Maximum byte size of any single string counted by value bytes except session tokens, of `inspect` output, and each CLI/REPL `=>` result line (`--quiet` skips final-result formatting); `string size limit exceeded` |
| Bytes size | 50 MiB | Maximum byte size of a single `Value::Bytes`; `bytes size limit exceeded` |
| File I/O | 10 MiB | Maximum byte size of what one `File.read` or `File.write` moves (§17.1); `file size limit exceeded` |
| Query results | 10,000 | Matching candidates scanned by one query or count; `query result limit exceeded` |
| In-memory backend bytes | 256 MiB | Estimated memory held by in-memory Firestore documents, Storage objects, and Auth users together, plus the writes that an open `batch` / `transaction` block has staged. Every path, field name, string, and byte sequence counts its length, Storage metadata, emails, and passwords included; each of them and every other value adds 64 bytes, each array and Map another 128, and each document, Map, object, and user another 512. A staged write counts like the document it carries, so until its block ends even a `delete` adds to the total. The fixed part is there because small values take far more memory than their content: an array of `nil` has none. Exceeding it is a positioned, uncatchable `BudgetError`: `in-memory backend byte limit exceeded (max N)`. Rejected writes roll back so the store never exposes the over-budget state. Only writes that grow the aggregate are checked: when a host lowers the ceiling below current usage, or passes in an already larger backend, deletes and writes that do not grow a document or object still succeed outside a block. What an emulator stores is governed by the real server quotas and does not count; the writes staged for it do. |
| Source length | 1 MiB | UTF-8 bytes |
| Tokens | 100,000 | Lexical tokens, including interpolation |
| Backend timeout | 5,000 ms | Per backend operation (`RuntimeLimits::backend_timeout`). Firestore enforces full operations; Auth and Storage apply one deadline across socket I/O but report support as false because synchronous DNS is not bounded. The `fl` CLI defaults to 30,000 ms **for the Firestore emulator only**; `--emulator-timeout-ms` / `FIRESTORE_EMULATOR_TIMEOUT_MS` change it. Auth and Storage keep 5,000 ms on the CLI too. |

- All budget errors use `ErrorKind::Budget` (or `Lex` / `Parse` when caused by lexing or parsing) and carry a source position. `Budget` is distinct from `Runtime` so a sandbox host can tell "the engine stopped the script" from "the script raised": a script that calls `raise("step limit exceeded")` is still `ErrorKind::Runtime`, and a real step-limit breach is `ErrorKind::Budget`. A limit detected while evaluating an expression points at that expression; a limit consumed between statements (such as the step limit) falls back to the nearest enclosing expression, or to the statement start at top level. Errors that exit user function calls carry the same `in <fn> at <line>:<col>` trace lines as other runtime errors (§10). A wall-clock limit exceeded before evaluation starts points to `1:1`.
- In-memory Firestore queries check the script wall clock before testing the first document and every 128 documents thereafter, including documents outside the requested collection or rejected by a filter. On expiry, the query fails with a budget error and returns no partial page or count. This check is cooperative. A single filter, comparison, or final page sort can still take time between checks. `limit(0).get()` and `limit(0).first()` skip the scan.
- `sort` / `sort_by` / `uniq` / `flatten` are bounded by the wall clock rather than by loop iterations: comparisons, key evaluations (`sort_by`), and elements (`uniq` / `flatten`) do not consume the loop-iteration budget, so sorting a shuffled 10,000-element array (the documented query-result ceiling) succeeds under the default budgets regardless of input order. All four look at the clock while they work and fail with `wall-clock limit exceeded`; a sort that is already comparing finishes first. Step, value-node, and other budgets are unchanged.
- A budget error aborts `batch` without applying any writes and aborts a `transaction`, preserving the same atomicity as an ordinary runtime error. The in-memory backend also looks at the clock before each write of a commit, and undoes the commit if the time is over. A budget error after commit is not reported as failure after successful persistent writes.
- **Three layers protect the native stack.** Call depth bounds plain recursion: a shallow user-function call uses about 12 KiB of stack in a debug build, so the default of 32 uses roughly 0.4 MiB. Evaluation nesting bounds the stack used inside a call body: every active evaluator frame is counted because one call whose body contains deeply nested arrays/maps, `if`/`while` bodies, or operator chains can exhaust the stack long before the call-depth budget fires (issue #317). Finally, on hosts where `stacker` can query the OS stack limit (Linux, macOS, Windows, and other targets), every expression, call dispatch, and block body checks the actual remaining native stack and stops with `native stack limit exceeded` when less than the 512 KiB reserve is left. That direct check catches block-invoking builtins, method dispatch, and contract validation, which add native frames the flat frame count cannot see. On a host with a 2 MiB stack (such as a libtest or Tokio worker thread), the default depth budgets stop every construct measured in a debug build below 1 MiB, so the direct check is the backstop for raised limits. On targets where `remaining_stack()` returns `None`, the evaluation-nesting budget is the fallback. `RuntimeLimits::unlimited()` disables both depth budgets and the native-stack guard together, as documented for trusted scripts. `max_eval_depth` defaults to 160, which is above the parser's 32 nesting depth, so non-recursive expressions the parser accepts can be evaluated; if `max_parser_depth` is raised, raise `max_eval_depth` with it. Hosts with larger stacks may raise `max_call_depth` / `max_eval_depth`; do not disable either budget on stacks smaller than 2 MiB, where deep evaluation may cause a process abort from stack overflow.
- **Parser depth protects the native stack too.** In a debug build on a 2 MiB stack, one level of nested parentheses costs about 22 KiB of native stack, nested array/Map literals about 24-25 KiB, and nested `if` blocks about 28 KiB; 91 nested parentheses exhaust the stack. The default limit of 32 stays below 1 MiB even for the deepest measured construct, so 95 nested parentheses (previously an abort) now report a positioned `parser nesting limit exceeded` error. The iterative postfix and binary-chain loops charge the same budget, so a chain such as `x.a.a...` is rejected while parsing instead of being built and then freed by a recursive `Drop`. Hosts with larger stacks may raise `max_parser_depth`; do not raise it on stacks smaller than 2 MiB.
- An AST passed by an embedding application to `eval_program` bypasses the parser, so the same depth budget is checked before entering `eval_block`. The error is `Parse` and points at the offending expression's span (the start of the program, `1:1`, when the failing statement has no expression span).
- The query-result limit applies to the **`where`-matching candidates scanned**, before the `order_by` implicit existence filter is applied. The backend stops when those candidates exceed the budget (without materializing the one candidate that proves the excess), then applies `order_by` / `offset` / `limit` to produce the page for the script. Thus `limit(3)` succeeds with 20 candidates if they are within budget and returns three items. `count()` uses the same bound on its local fallback and charges every filter-matching candidate (not only the subset that carries every `order_by` field) so `get()` and `count()` on the same query exceed or stay under the budget together; the returned count is still the subset that passes the `order_by` existence filter, so unpaged `get().len() == count()` holds whenever both finish within budget. In-memory stops iterating references and the emulator drops the query stream after `max + 1` filter matches, so neither materializes all candidate payloads. Custom `Firestore` implementations that rely on the trait's compatibility defaults inherit the same contract. `limit(0)` is the exception: it short-circuits to `[]` before any scan on both backends and is therefore never a budget violation, even with a budget of `0`.
- The string-size and bytes-size limits apply to every single string and byte sequence, no matter how a script gets it: from a literal, an operator, a method, a file, or a backend. Evaluation stops with `string size limit exceeded` or `bytes size limit exceeded`.
- The value-byte budget bounds the **aggregate** payload of one value tree, so many individually valid strings or byte sequences cannot be cloned into one value past the limit. It counts, at any nesting depth, the byte length of every `Str`, `Bytes`, and opaque display value, every `Map` key, the path or ID inside a document, collection, or collection-group reference, a query's source and the field names in its `where` / `order_by` clauses (`where` operands are values of their own), and an `AuthSession`'s user fields and tokens. Container overhead, other scalars, and function bodies count zero. Array literals, map literals, call arguments, and `array(...)` charge each element as it is appended, and array-returning methods (`map`, `map_with_index`, and the `sort_by` key list) charge the values they accumulate, so an amplification such as `array(b, b, ...)` or `[b, b, ...]` fails with `value byte limit exceeded` on the element that crosses the budget instead of allocating gigabytes first. The budget is inclusive: a value at exactly the limit is accepted. The emulator backend applies this budget and the node budget already while it receives the result of a `get()` without `offset` and `limit`, so such a call fails at the first document that is too much and not after the last one.

### Embedding API

Budgets can be configured with `RuntimeLimits`. Finite defaults apply to **both** library embedding and the `fl` CLI.

```rust
let limits = RuntimeLimits::default()
    .with_max_call_depth(32)
    .with_max_eval_depth(160);
let mut rt = Runtime::with_limits(backend, limits);
let out = rt.run(source)?;
let usage = rt.usage();   // steps / loop_iterations / max_call_depth / max_eval_depth / ...
```

Each budget can be overridden with `RuntimeLimits` builders such as `with_max_call_depth`, `with_max_eval_depth`, `with_max_steps`, `with_max_loop_iterations`, `with_max_wall_clock`, `with_max_parser_depth`, `with_max_value_depth`, `with_max_value_bytes`, `with_max_string_bytes`, `with_max_bytes_size`, `with_max_live_binding_bytes`, `with_max_live_binding_nodes`, `with_max_in_memory_backend_bytes`, and `with_max_query_results`. `with_backend_timeout` sets the shared backend deadline; `with_firestore_timeout` overrides it for Firestore only. `Runtime::set_limits` can change limits on a running runtime.

### Disabling Budgets (Trusted Scripts)

`Runtime::new_unlimited` / `RuntimeLimits::unlimited()` are an **explicit opt-in** that disables all budgets. Use them only with trusted scripts, never with user input or uploaded scripts. `fl --unlimited` is the CLI equivalent for trusted scripts. `--unlimited` and explicit `--max-*` flags compose order-independently: `--unlimited` selects the all-disabled base, and every explicit `--max-*` is applied on top, so `fl --max-steps 1 --unlimited` and `fl --unlimited --max-steps 1` both keep the explicit step cap. The Firestore-only `--emulator-timeout-ms` flag follows the same rule: an explicit value wins over `--unlimited` in either flag order, while the `FIRESTORE_EMULATOR_TIMEOUT_MS` environment fallback is cleared along with the other budgets by `--unlimited`.

The generic synchronous `Firestore` trait cannot forcibly interrupt arbitrary implementations, so `backend_timeout` is enforced by the built-in `FirestoreEmulator` (check with `Runtime::backend_timeout_supported()`). Custom backends must implement their own timeout. A Firestore-only deadline can be set with `RuntimeLimits::firestore_timeout` (or `with_firestore_timeout`); Auth and Storage keep using `backend_timeout`. Backend-call timeouts are reported as `ErrorKind::Backend` to preserve the cause and are positioned like other backend errors (§10). `Firestore::set_wall_clock` tells a backend how much time the script has, for one that applies the writes of a commit itself. `Firestore::set_value_limits` passes the value budgets to a backend so that it can stop receiving early. The runtime checks every result anyway. `File.read` and `File.write` have no timeout: while a file system does not answer, for example a network mount that is gone, the script waits, also beyond its wall-clock limit.

## 14. Out of Scope (MVP)

The following are explicitly **unsupported**. Do not implement them or imply support in the README.

- Float (numbers are Int only). `JSON.parse` / `YAML.parse` reject non-integer number syntax (for example `1.5` or `1e3`) and integer values outside the 64-bit signed range with a positioned parse error instead of producing an `Opaque` value (§17.2).
- Authenticated access to production Firestore
- Authenticated access to production Cloud Storage (automatic ID token acquisition, OAuth, etc.). The emulator client accepts an explicit bearer token option for testing; without one, requests are unauthenticated and governed by local rules.
- **Connecting to production Firebase Authentication** (`AuthEmulator` supports only the local emulator)
- Server-side token revocation on Auth sign-out
- ID token refresh (there is no `auth_refresh`; call `auth_sign_in` after expiration)
- Sign-in methods other than the Auth provider (OAuth / anonymous / MFA)
- Firestore rules evaluation through Auth (attaching a token to Firestore requests)
- Automatic transaction retries
- Cursor-based pagination (`start_after`, etc.; use `order_by` + `offset` + `limit` instead)
- Listeners (real-time subscriptions) and index-dependent features
- mruby compatibility beyond the subset described in this document

## 15. Known Limitations and Implementation Notes

There are currently no unresolved limitations in §7 `where` comparisons across types (including the handling of Nil, Array, Map, and missing fields). Even when the emulator uses Firestore server filters to narrow candidates, the shared client-side matcher in §7 makes the final decision.

| Item | Current behavior | Planned |
|------|-----------|------|
| Bare method access | Map and AuthSession always read fields, including missing fields; other values call methods with zero arguments and no block. Methods needing arguments or a block still require them. | — |
| Auth session persistence | Sessions are held only in process memory and are not persisted between script runs. | backlog |

## 16. Cloud Storage API

The Cloud Storage MVP CRUD API is provided as global functions and uses object paths separate from Firestore `doc()` / `col()` paths.

### 16.1 Values and Paths

- `bytes([0, 255, 128])` creates `Value::Bytes`. Array elements must be Int values in `0..=255`. Strings are not implicitly converted to UTF-8, so arbitrary downloaded bytes can be compared with `storage_download()`.
- A Storage object path consists of one or more non-empty segments joined by `/`; `"avatars/alice.png"` and `"a/b/c"` are valid. Firestore document even/odd segment rules do not apply. A path is limited to **1,024 UTF-8 bytes**; longer paths fail with `invalid storage object path` (`path exceeds 1024 bytes`). Leading or trailing `/`, `//`, an empty path, or NUL/control characters cause `invalid storage object path`.
- Paths and content types are validated identically by the in-memory and emulator backends. The default content type is `application/octet-stream`.

### 16.2 CRUD

| Function | Return value | Description |
|------|--------|------|
| `storage_upload(path, bytes_value, content_type: "image/png")` | Metadata Map | Creates or replaces an object. Content type can also be positional, but positional and keyword values cannot both be supplied. The returned `name`, `bucket`, `content_type`, `size`, etc. can be inspected. |
| `storage_download(path)` | Bytes | Returns the object bytes unchanged; the HTTP body is not converted to UTF-8. |
| `storage_metadata(path)` | Metadata Map | Returns object metadata, including `generation`, `metageneration`, `size`, and `content_type`. |
| `storage_exists(path)` | Bool | Checks metadata without downloading the object. Returns `true` on success or `false` when the object is missing. All other errors propagate, including permission and invalid metadata errors. |
| `storage_delete(path)` | Nil | Deletes the object. A missing object returns `storage object not found`. |

`Storage.exists("avatars/alice.png")` and `storage_exists("avatars/alice.png")` perform the same check. The object may change between this check and a later operation.

Metadata Map keys use snake_case (`name`, `bucket`, `content_type`, `size`, `generation`, `metageneration`, `time_created`, `updated`, `md5_hash`, `crc32c`, `etag`, `cache_control`, `content_disposition`, `metadata`). Optional values absent from the server response are `nil`. The emulator adapter also verifies that `size` matches the uploaded byte count. Storage APIs are not staged by Firestore `batch` / `transaction`; calling them inside either produces `storage APIs are not allowed inside ...`.

### 16.3 Errors and Authentication

- Invalid paths produce `invalid storage object path: ...`; invalid MIME types produce `invalid storage content type: ...`; malformed JSON produces `invalid storage metadata ...`; and size mismatches produce `storage metadata size mismatch ...`.
- A 404 from download / metadata / delete is normalized across backends to `storage object not found: <path>`.
- `StorageEmulator` is created from `FIREBASE_STORAGE_EMULATOR_HOST` and a project ID. Without an explicit authorization header, requests are unauthenticated and governed by Storage emulator rules. The Rust client’s `with_auth_token()` or CLI’s `FIREBASE_STORAGE_AUTH_TOKEN` adds a bearer header for rules testing; production authentication and automatic token acquisition are out of MVP scope.
- The Storage emulator of the Firebase CLI (seen in 15.31.0) decodes the path in a URL twice. An object whose path has a `%` can be uploaded, but then `storage_download`, `storage_metadata`, `storage_exists`, and `storage_delete` look for another path. A `%` without two hexadecimal digits after it makes the emulator exit.

### 16.4 Local Quickstart

```bash
export FIREBASE_PROJECT_ID=demo-flare
firebase emulators:exec --config firebase.emulators.json --only storage --project demo-flare \
  'cargo test --test storage_emulator -- --nocapture'
```

`storage.emulator.rules`, referenced by `firebase.emulators.json`, allows all objects as a local CRUD fixture, while `storage.rules` in `firebase.json` denies access. Production rules, listing, resumable uploads, public URLs, object generation operations, and authenticated production access are separate concerns.

## 17. IO and Data Format APIs

Flare provides local file system IO and structured data format codecs (`JSON`, `CSV`, `YAML`) to support seed loading, fixtures, data migration, and export / backup workflows.

### 17.1 IO and File Modules

The hierarchical submodule structure `IO.File` is implemented through runtime module dispatch without modifying parser syntax: evaluating `IO.File` returns the submodule `Value::Module(BuiltinModule::File)`.

`IO.print` preserves all existing line endings, including a CSV string's final newline. `puts` still adds one newline after every argument, even when that argument already ends in a newline; `puts()` writes nothing. For example, `fl --quiet -e 'IO.print(CSV.generate([["a", "b"]]))'` emits exactly `a,b\n`, while `puts` emits `a,b\n\n`. `IO.print` has no global alias: user-defined `print` and `io_print` functions remain available. It rejects keywords and blocks, uses the same per-value `max_string_bytes` display limit as `puts`, and leaves preceding values written if a later value exceeds the limit. Like `puts`, it writes stdout even when file IO is unavailable; write and flush errors propagate and can be rescued.

`IO.warn` writes to process stderr using the same per-value `to_s` formatting, added newline, and display limit as `puts`. A value over the limit is not partially printed; earlier values remain written. No arguments writes nothing. It returns nil, rejects keywords and blocks, and works without file IO. Write errors propagate and can be rescued. There is no global alias: `warn` and `io_warn` remain available for user-defined functions. `--quiet` leaves explicit `IO.warn` output visible while suppressing final results, so progress stays separate from exported data:

```sh
fl --quiet -e 'IO.print(CSV.generate([["a", "b"]])); IO.warn("exported 1 row")' > export.csv
```

The file contains exactly `a,b\n`; stderr contains `exported 1 row\n`.

| Function | Return value | Description |
|------|--------|------|
| `IO.warn(v, ...)` | nil | Writes each value to process stderr on its own line, with the same display rules as `puts`. |
| `IO.print(v, ...)` | nil | Writes each value's `to_s` representation to process stdout in order, without adding separators or newlines, then flushes stdout. No arguments writes nothing. |
| `IO.args()` | Array of Str | Returns explicitly supplied script arguments in order, or `[]` by default. Available without file IO; rejects positional arguments, keywords, and blocks. |
| `IO.File.read(path, binary: false)` | Str or Bytes | Reads a local file. Returns UTF-8 `Str` if valid text, or `Bytes` if invalid UTF-8. With `binary: true`, always returns the original `Bytes`. |
| `IO.File.write(path, content)` | Int | Writes `Str` or `Bytes` to a local file, overwriting existing files and automatically creating parent directories. Returns the number of bytes written. |
| `File.read(path, binary: false)` / `IO.read(path, binary: false)` | Str or Bytes | Shorthand aliases for `IO.File.read` with the same optional argument. |
| `File.write(path, content)` / `IO.write(path, content)` | Int | Shorthand aliases for `IO.File.write(path, content)`. |

`IO.args()` has no global alias and reserves neither `args` nor `io_args`. Embedded runtimes receive only strings supplied with `Runtime::set_args(Vec<String>)`; process arguments are never read. Supplied arguments persist across runs until replaced, including REPL inputs. The returned array uses the ordinary value node, depth, byte, and per-string limits, including after runtime limits change; budget errors cannot be rescued. Assigning the result also uses the ordinary live-binding limits.

`binary` must be a Bool and is checked before reading the file. Omitting it or passing `false` keeps UTF-8 detection, including returning `Str` for empty files and valid UTF-8 containing NUL. Passing `true` preserves every byte for empty files, UTF-8 text, NUL-containing data, and invalid UTF-8 alike. All read forms accept the option positionally or by keyword, but not both, and reject unknown or repeated keywords, extra arguments, and blocks.

```ruby
Storage.upload("backups/report.txt", File.read("report.txt", binary: true))
File.write("restored.txt", Storage.download("backups/report.txt"))

IO.read("report.txt", binary: true)
IO.File.read("report.txt", true)
file_read("report.txt", binary: true)
io_read("report.txt", true)
```

#### Security and Resource Limits
- `RuntimeLimits.max_file_io_bytes` (default 10 MiB, CLI `--max-file-io-bytes`) bounds file reads and writes. Beyond it they fail with `file size limit exceeded (max N)`, which `rescue` cannot catch, before a large file is read into memory or anything is written.
- `RuntimeLimits.max_bytes_size` also applies to `Bytes` returned by a read, including `binary: true`. Exceeding it reports `bytes size limit exceeded (max N)` and bypasses `rescue`.
- `Services` provides `UnavailableIO` for sandboxed or embedded environments where local file access is forbidden. Invoking any file IO function returns `CapabilityError(ServiceId::IO)` before evaluating argument side effects.

#### Atomic Writes and Special Files
- On POSIX, `IO.File.write` to a regular file (or a not-yet-existing destination) is atomic: the content is written to a temporary file in the destination directory and renamed over the destination, so a reader never observes a truncated file. Because the destination is replaced by a new inode, any existing hard links to the previous destination keep pointing at the old content (they are not updated in place). Preserve the hard link by copying the new content into one of the existing names with a tool that writes in place, or by reading, truncating, and rewriting through the same inode.
- `IO.File.write` to `/dev/stdout` or `/dev/stderr` writes to that stream of the process, in order with the output of `puts`, whether it goes to a terminal, a pipe, or a file. `File.write("/dev/stdout", JSON.generate(...))` therefore also works in a pipeline.
- If the destination already exists and is a device node (such as `/dev/null`), `IO.File.write` writes to it directly, preserving the special file. This prevents a root process from replacing a device node with a regular file.
- `IO.File.read` reads regular files only, also through a symbolic link or as `/dev/stdin` when a file is redirected to it. `IO.File.write` accepts regular files and device nodes. Anything else, such as a directory, a FIFO, a socket, or the terminal (`/dev/tty`) for reading, is refused with `InvalidInput`: waiting for the other end would not end with the wall-clock budget.

### 17.2 Data Format Codecs

Data codecs operate purely in memory and remain available even when `UnavailableIO` is configured. `JSON.generate`, `YAML.generate`, and `CSV.generate` enforce `RuntimeLimits.max_string_bytes` (CLI `--max-string-bytes`) while writing and report `string size limit exceeded`; `max_file_io_bytes` applies only to file IO, not to codecs.

| Module | Method | Return value | Description |
|------|--------|--------|------|
| `JSON` | `JSON.parse(str)` | Map / Array / Scalar | Parses a JSON string into corresponding flare `Value`s. |
| `JSON` | `JSON.generate(value, pretty: false)` | Str | Serializes a value to JSON string. Set `pretty: true` for indented formatting. |
| `CSV` | `CSV.parse(str, headers: false, delimiter: ",")` | Array | Parses CSV string. When `headers: true`, returns an Array of Maps keyed by header columns; otherwise returns an Array of Arrays of strings. |
| `CSV` | `CSV.generate(rows, headers: columns, delimiter: ",")` | Str | Serializes an Array of Maps (with headers) or Array of Arrays to a CSV string. Optional `headers` selects Map columns in the given order. |
| `YAML` | `YAML.parse(str)` | Map / Array / Scalar | Parses a YAML string into corresponding flare `Value`s. |
| `YAML` | `YAML.generate(value)` | Str | Serializes a value to YAML string. |

Numbers follow the Int-only rule (§14). `JSON.parse` and `YAML.parse` return `Value::Int` only for integer values that fit in a 64-bit signed integer, and `-0` parses as `Int(0)`. Errors are positioned at the `JSON.parse` / `YAML.parse` call site. Unless a limit is exceeded, the message ends with the place in the document, for example `JSON.parse error: trailing comma at line 3 column 1`; columns count characters. The messages in this section leave the place out.

- Float syntax (a JSON number token containing `.`, `e`, or `E`, or a YAML scalar resolved as a float, such as `1.5` or `1e3`) fails with `JSON.parse error: number 1.5 is not an integer (Float is unsupported)` / `YAML.parse error: ...`. YAML reports the number as it is written; JSON may normalize the exponent (`1e3` is reported as `1e+3`).
- Integers outside the `i64` range fail with `JSON.parse error: number -9223372036854775809 is out of range for Int` / `YAML.parse error: ...`.

Neither codec returns `Opaque` for a number; `Opaque` is reserved for emulator reads (§3).

`YAML.parse` reads one document of YAML 1.2; a second one is an error. A plain scalar means what the core schema says: `null`, `~`, or no text at all is nil, `true` and `false` are Bool, and decimal, `0x`, and `0o` numbers are Int, as are binary ones (`0b`), which the schema lacks. Any other plain scalar is text, for example `yes`, `017`, `1_000`, or `2026-12-25`. An alias stands for the last value before it that has an anchor of that name.

`JSON.generate` and `YAML.generate` write some values that the formats have no form for: a Timestamp as RFC 3339 text, a reference as its path or id, Bytes as an array of numbers from 0 to 255, `array_union(...)` and `array_remove(...)` as an array, an AuthSession as its user, one of its tokens as the name of the token (`id_token`), and an `Opaque` value as the text that `puts` shows. Any other value fails with its type, for example `cannot convert Function to JSON` or `cannot convert QueryRef to YAML`.

Flare maps are keyed by strings, while YAML mappings accept arbitrary keys. `YAML.parse` converts mapping keys with these rules:

- String keys keep their content.
- Boolean, integer, and null keys become `true`, `false`, the decimal number, and `null`. A number that Int cannot hold is no error in a key: `1.10` keeps its text.
- A tagged key is decoded from the tag's value; the tag itself is ignored, matching tagged values elsewhere in the document.
- Sequence and mapping keys have no string form and produce `YAML.parse error: unsupported mapping key of type Sequence` or `... of type Mapping`.

Keys that collide after conversion, such as the number `1` and the string `"1"`, produce `YAML.parse error: duplicate map key "1"`.

`YAML.generate` writes block style. It quotes a string, also as a key, only where a reader could take it for something else, for example `'null'`, `'0x1F'`, `'017'`, or `'<<'`, so converted keys stay strings. This includes readers of YAML 1.1, such as those of Ruby and Python: without quotes they take `no`, `1_000`, `12:30`, and `2026-12-26` for a Boolean, two numbers, and a date. A Timestamp has no quotes, so they take it for a time. A string with line breaks becomes a literal block (`|`). Characters that YAML cannot hold as they are, such as control characters, are escaped in double quotes.

`JSON.parse` applies the same rule: a repeated object key at any depth is `JSON.parse error: duplicate map key "a"`, so importing a JSON document cannot silently drop a repeated field.

`YAML.parse` applies the YAML 1.1 merge key (`<<`): the value is either a single mapping or a sequence of mappings, whose entries are merged into the containing mapping with "first source wins" inside the sequence, and with any explicit key on the containing mapping overriding every merged value regardless of its position relative to `<<`. Only a plain `<<` merges; in quotes, or with the tag `!!str`, it is a key like any other. Using `<<` with a value that is not a mapping or a sequence of mappings fails with `YAML.parse error: merge key << value must be a mapping or sequence of mappings, got <Type>`.

`CSV.generate` writes each cell through the same scalar conversion for Map-row and Array-row inputs. `Str` passes through unchanged; `Nil` is the empty string; `Int` and `Bool` use their `to_string` form; `Timestamp` emits the RFC 3339 spelling that `JSON.generate` uses; and `DocRef`, `CollectionRef`, and `CollectionGroupRef` emit their path or id. Composite or binary cells (`Array`, `Map`, `Bytes`, and any other non-scalar value) fail with `cannot convert <Type> to CSV` instead of writing a flare `inspect` representation into the output.

Both `CSV.parse` and `CSV.generate` accept the keyword `delimiter:`. The default is a comma. Use a single ASCII character other than CR, LF, NUL or double quote. Fields containing the delimiter are quoted on output. For example, to convert semicolon-separated data to TSV and reorder the columns, use the following script.

```ruby
rows = CSV.parse("name;age\nAda;37\n", headers: true, delimiter: ";")
CSV.generate(rows, delimiter: "\t", headers: ["age", "name"])
```

For Map rows, `CSV.generate` accepts `headers` as a nonempty Array of distinct strings. Only those keys are emitted, in the given order. Missing keys become empty cells. Unselected values are skipped. Empty input still emits the explicit header row. Array rows cannot use this option. Invalid headers, duplicate names, or supplying the option both positionally and by keyword are errors. By default, the writer collects Map keys in first-seen order and emits Array rows without a header. Empty input then produces an empty string. Explicit headers and cells use the same CSV quoting and output size limit.

```ruby
rows = [{name: "Ada", age: 37, details: {team: "A"}}, {name: "Bob"}]
CSV.generate(rows, headers: ["name", "age"])
# => "name,age\nAda,37\nBob,\n"
csv_generate([], ["name", "age"])
# => "name,age\n"
```

Every record must have as many fields as the first one, which is the header row with `headers: true`. Otherwise `CSV.parse` fails with `CSV.parse error: record N (line L): expected M fields, found K`, and `CSV.generate` with `CSV.generate error: record N: expected M fields, found K`; both can be rescued. `line L` is the first physical line of the record. CR, LF, and CRLF each count as one line break, including inside quoted fields. Limits apply to each field as it is read, so a record with too many fields is refused before it is complete. The header row does not count towards the value budgets; its names count as the keys of every data row.

`JSON.parse`, `CSV.parse`, and `YAML.parse` all strip one leading UTF-8 BOM (`U+FEFF`) before parsing, matching the script reader (§2) so files produced by Windows editors round-trip without a decode error.

`JSON.parse` and `YAML.parse` build the resulting `Value` as a streaming deserializer visits each event, charging `max_value_depth`, `max_value_nodes`, and `max_value_bytes` while the parse runs. A payload that crosses a budget is rejected before the full DOM is allocated; for `YAML.parse` this also stops anchor / alias amplification, because an alias costs as much as the value that it stands for. Exceeding a budget is a positioned, uncatchable `BudgetError` with the same message as for any other value: `value node limit exceeded (max N)`, `value nesting limit exceeded (max N)`, or `value byte limit exceeded (max N)`.

A document may also nest only as deeply as the native stack has room for: 4 KiB for each level, on top of the 512 KiB reserve (§13). That is about 1,900 levels with an 8 MiB stack, and 128 where the runtime cannot tell the size of the stack. Beyond that, `JSON.parse` and `YAML.parse` fail with `native stack limit exceeded`, also with `RuntimeLimits::unlimited()`: a trusted script may still read a document from elsewhere.
