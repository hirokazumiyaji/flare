//! Firestore のサイズ・深さ・パス制限。
//!
//! 値は Firestore のドキュメントデータモデルの上限に対応する。in-memory と
//! emulator の両 backend が同じ値と同じエラー文言を観測できるよう、制限値の
//! 定義先をこのモジュールに集約する。runtime の実行予算 (`crate::limits`) とは
//! 独立しており、`RuntimeLimits::unlimited()` でも無効化されない。

/// 1 つの値(`Str` / `Bytes`)の最大 UTF-8 バイト数。
///
/// Firestore の document 上限 1 MiB から値を 1 個だけ入れるときの
/// オーバーヘッドを引いた値。emulator はこれを超える値を
/// `The value of property ... is longer than 1048487 bytes.` で拒否する。
pub(crate) const MAX_VALUE_BYTES: usize = 1_048_487;

/// 1 entity(document)の最大バイト数(1 MiB)。
///
/// この validator はフィールド名と値の UTF-8 バイト数の合計で数える
/// (詳細は [`crate::firestore::validate_firestore_entity_size`])。
pub(crate) const MAX_ENTITY_BYTES: usize = 1_048_576;

/// Map の最大ネスト段数。
///
/// document 直下の field が持つ Map を 1 段目とし、document root の Map と
/// Array は段数に数えない。Firestore はこれを超える深さを
/// `Property ... contains an invalid nested entity.` で拒否する。
pub(crate) const MAX_MAP_NESTING_LEVELS: usize = 20;

/// document path の最大 collection/document ペア数。
///
/// 100 ペア = 200 セグメント。Firestore はこれを超える path を
/// `Key path is too long. Cannot exceed 100 elements.` で拒否する
/// (emulator の "elements" は pair を指す)。
pub(crate) const MAX_DOCUMENT_PATH_ELEMENTS: usize = 100;

/// field path(クエリの `where` / `order_by` と更新 mask)の上限値。
///
/// Firestore emulator は 1,500 バイトの path も
/// `property path is longer than 1500 bytes.` で拒否する
/// (受け付けるのは 1,499 バイトまで)。メッセージは emulator に合わせる。
pub(crate) const MAX_FIELD_PATH_BYTES: usize = 1500;

/// The most names that the field path of an `update` or a merge may have.
pub(crate) const MAX_FIELD_PATH_NAMES: usize = 20;

/// field 名の最大 UTF-8 バイト数。Firestore では field path と同じ上限。
pub(crate) const MAX_FIELD_NAME_BYTES: usize = MAX_FIELD_PATH_BYTES;

/// クエリ filter の indexed string 値の最大長。
///
/// Firestore は 1,500 バイト以上の filter 値・field path を拒否する。
pub(crate) const MAX_QUERY_STRING_BYTES: usize = 1500;

/// `in` / `array_contains_any` の配列の最大要素数。
pub(crate) const MAX_IN_FILTER_VALUES: usize = 30;

/// `not-in` の配列の最大要素数。
pub(crate) const MAX_NOT_IN_FILTER_VALUES: usize = 10;

/// Timestamp が表現できる最小秒 (0001-01-01T00:00:00Z)。
pub(crate) const MIN_TIMESTAMP_SECONDS: i64 = -62_135_596_800;

/// Timestamp が表現できる最大秒 (9999-12-31T23:59:59Z)。
pub(crate) const MAX_TIMESTAMP_SECONDS: i64 = 253_402_300_799;
