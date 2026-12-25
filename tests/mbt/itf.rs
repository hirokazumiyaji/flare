//! Traces in the Informal Trace Format (ITF) of Quint and Apalache.

use std::path::Path;

use serde_json::Value as Json;

/// The traces of a model: a name, and one JSON value for each state.
pub fn traces(model: &str) -> Vec<(String, Vec<Json>)> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = std::fs::read_dir(folder.join("specs/traces").join(model)).unwrap();
    let read = |file: std::io::Result<std::fs::DirEntry>| {
        let path = file.unwrap().path();
        let trace = std::fs::read_to_string(&path).unwrap();
        let trace: Json = serde_json::from_str(&trace).unwrap();
        let variable = text(&trace["vars"][0]);
        let states = trace["states"].as_array().unwrap().iter();
        let states = states.map(|state| plain(&state[variable])).collect();
        (path.display().to_string(), states)
    };
    files.map(read).collect()
}

/// Numbers, Maps and tuples without the notation of ITF.
fn plain(json: &Json) -> Json {
    let object = match json {
        Json::Array(items) => return items.iter().map(plain).collect(),
        Json::Object(object) => object,
        other => return other.clone(),
    };
    if let Some(number) = object.get("#bigint") {
        return serde_json::from_str(text(number)).unwrap();
    }
    if let Some(entries) = object.get("#map") {
        let entries = entries.as_array().unwrap().iter();
        let entry = |entry: &Json| (text(&entry[0]).to_string(), plain(&entry[1]));
        return entries.map(entry).collect();
    }
    match object.get("#tup") {
        Some(items) => plain(items),
        None => object.iter().map(|(k, v)| (k.clone(), plain(v))).collect(),
    }
}

pub fn text(json: &Json) -> &str {
    json.as_str().unwrap_or_else(|| panic!("no text: {json}"))
}

/// The name and the content of a variant.
pub fn variant(json: &Json) -> (&str, &Json) {
    (text(&json["tag"]), &json["value"])
}
