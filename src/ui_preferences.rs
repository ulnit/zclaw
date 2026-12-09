//! Machine-level Desktop/Webapp UI preferences (hermes `hermes_cli/ui_preferences.py` parity).
//!
//! One JSON document per machine beside the ulnclaw root: native Desktop writes
//! it through its preload capability and every browser that opens this machine's
//! Webapp writes it through `/api/ui-preferences`. Deliberately neither per
//! profile nor per gateway connection; a key that is scoped (`….profile.<name>`)
//! carries its scope in its own name.
//!
//! On-disk contract (shared with the Electron writer, keep in lockstep):
//! * document `{"version": 1, "revision": <int>, "values": {<key>: <string>}}`;
//! * a write merges per key under the `<store>.lock` directory lock, bumps
//!   `revision` and lands by temp file + rename; a `null` value deletes;
//! * `generation` names one store's lifetime: a write that finds no readable
//!   store starts a new one;
//! * a `seed` write only ADDS the keys the store lacks;
//! * only a missing file reads as "no store": any other read failure refuses
//!   the write (busy) instead of merging over nothing.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

pub const STORE_NAME: &str = "ui-preferences.json";
const KEY_PREFIXES: [&str; 3] = ["hermes.desktop.", "hermes-desktop-", "hermes-onboarding-"];
const MAX_KEY_CHARS: usize = 256;
const MAX_VALUE_CHARS: usize = 256 * 1024;
const MAX_KEYS: usize = 512;
const MAX_TOTAL_CHARS: usize = 2 * 1024 * 1024;
const LOCK_WAIT_S: f64 = 3.0;
const LOCK_STALE_S: f64 = 10.0;
const LOCK_POLL_S: f64 = 0.02;

static THREAD_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum PreferencesError {
    /// A write the store refuses (bad key, value or size); the route answers 400.
    Invalid(String),
    /// Another writer held the store lock past the wait; the route answers 503.
    Busy(String),
}

impl std::fmt::Display for PreferencesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreferencesError::Invalid(m) => write!(f, "{m}"),
            PreferencesError::Busy(m) => write!(f, "{m}"),
        }
    }
}

/// The machine's preferences file, beside the ROOT ulnclaw home (never a
/// profile's home): a profile home (`<root>/profiles/<name>`) names its root,
/// any other home is its own root.
pub fn store_path() -> PathBuf {
    let home = crate::config::ulnclaw_home();
    let root = if home.parent().map(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()) == Some("profiles".into())).unwrap_or(false) {
        home.parent().and_then(Path::parent).map(|p| p.to_path_buf())
    } else {
        Some(home.clone())
    };
    root.unwrap_or_else(|| home.clone()).join(STORE_NAME)
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub exists: bool,
    pub revision: u64,
    pub values: BTreeMap<String, String>,
    pub generation: Option<String>,
}

fn sanitize(doc: &serde_json::Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = doc.get("values").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

/// `(snapshot, corrupt)`. A missing file is no store; an unparseable one is no
/// store too (corrupt), so clients re-import into a fresh generation. Any
/// other read failure raises `Busy`: it says nothing about the content, and
/// merging over it would drop every key.
fn read_store(path: &Path) -> Result<(Snapshot, bool), PreferencesError> {
    let raw = match fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Snapshot::default(), false)),
        Err(e) => return Err(PreferencesError::Busy(format!("preferences store is unreadable: {e}"))),
    };
    let doc: serde_json::Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(d) => d,
        Err(_) => return Ok((Snapshot::default(), true)),
    };
    if !doc.is_object() {
        return Ok((Snapshot::default(), true));
    }
    Ok((
        Snapshot {
            exists: true,
            revision: doc.get("revision").and_then(|v| v.as_u64()).unwrap_or(0),
            values: sanitize(&doc),
            generation: doc.get("generation").and_then(|v| v.as_str()).map(|s| s.to_string()),
        },
        false,
    ))
}

/// `{"exists", "revision", "values"[, "generation"]}` for the machine's store.
pub fn read_preferences() -> Result<Snapshot, PreferencesError> {
    read_store(&store_path()).map(|(s, _)| s)
}

fn validate(changes: &BTreeMap<String, Option<String>>) -> Result<(), PreferencesError> {
    for (key, value) in changes {
        if !KEY_PREFIXES.iter().any(|p| key.starts_with(p)) || key.len() > MAX_KEY_CHARS {
            return Err(PreferencesError::Invalid(format!("unsupported preference key: {key:?}")));
        }
        if let Some(v) = value {
            if v.len() > MAX_VALUE_CHARS {
                return Err(PreferencesError::Invalid(format!("unsupported value for {key}")));
            }
        }
    }
    Ok(())
}

fn owner_file(lock_dir: &Path) -> PathBuf {
    lock_dir.join("owner")
}

fn owns(lock_dir: &Path, token: &str) -> bool {
    fs::read_to_string(owner_file(lock_dir)).map(|s| s.trim_start_matches('\u{feff}') == token).unwrap_or(false)
}

fn release(lock_dir: &Path, token: &str) {
    if !owns(lock_dir, token) {
        return;
    }
    let _ = fs::remove_file(owner_file(lock_dir));
    let _ = fs::remove_dir(lock_dir);
}

fn break_if_stale(lock_dir: &Path) {
    let Ok(meta) = fs::metadata(lock_dir) else { return };
    let Ok(modified) = meta.modified() else { return };
    let age = SystemTime::now().duration_since(modified).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if age <= LOCK_STALE_S {
        return;
    }
    let _ = fs::remove_file(owner_file(lock_dir));
    let _ = fs::remove_dir(lock_dir);
}

/// Cross-process lock shared with the Electron writer: the `<store>.lock`
/// directory, whose `owner` file names the holder. Returns the lock dir and
/// token on success.
fn acquire_store_lock(path: &Path) -> Result<(PathBuf, String), PreferencesError> {
    let lock_dir = path.with_file_name(format!("{}.lock", path.file_name().unwrap_or_default().to_string_lossy()));
    let token = format!("{}-{}", std::process::id(), random_token());
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(LOCK_WAIT_S);
    let _guard = THREAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match fs::create_dir(&lock_dir) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                break_if_stale(&lock_dir);
                if std::time::Instant::now() > deadline {
                    return Err(PreferencesError::Busy("preferences store is busy".into()));
                }
                std::thread::sleep(Duration::from_secs_f64(LOCK_POLL_S));
            }
            Err(e) => return Err(PreferencesError::Busy(format!("preferences store is unreadable: {e}"))),
        }
    }
    let _ = fs::write(owner_file(&lock_dir), &token);
    Ok((lock_dir, token))
}

fn random_token() -> String {
    // 16 hex chars — hermes uses secrets.token_hex(8); mix pid + nanos + address-space entropy.
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0) as u64;
    let entropy = &nanos as *const _ as u64;
    let mixed = nanos ^ entropy.rotate_left(17) ^ ((std::process::id() as u64) << 32);
    format!("{mixed:016x}")
}

// --------------------------------------------------------------------------- 
// 3-way rebase for JSON list/record values (mirrors ui-preferences-merge.ts)
// ---------------------------------------------------------------------------

fn parse_json_container(raw: Option<&str>) -> Option<serde_json::Value> {
    let raw = raw?;
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) if v.is_object() || v.is_array() => Some(v),
        _ => None,
    }
}

fn canonical_json(value: &serde_json::Value) -> String {
    // serde_json preserves insertion order only with preserve_order; canonical
    // form here = compact serialization (object key order stable per map impl).
    serde_json::to_string(value).unwrap_or_default()
}

fn same_json(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    canonical_json(a) == canonical_json(b)
}

fn rebase_list(base: &serde_json::Value, theirs: &serde_json::Value, mine: &serde_json::Value) -> serde_json::Value {
    let arr = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
    let b = arr(base);
    let t = arr(theirs);
    let m = arr(mine);
    let key = |v: &serde_json::Value| canonical_json(v);
    let base_keys: Vec<String> = b.iter().map(key).collect();
    let theirs_keys: Vec<String> = t.iter().map(key).collect();
    let mine_keys: Vec<String> = m.iter().map(key).collect();
    let base_set: std::collections::HashSet<String> = base_keys.iter().cloned().collect();
    let theirs_set: std::collections::HashSet<String> = theirs_keys.iter().cloned().collect();
    let mine_set: std::collections::HashSet<String> = mine_keys.iter().cloned().collect();

    // reordered(keys, key_set): the base-relative order of `keys` differs from base's own order.
    let reordered = |keys: &[String], key_set: &std::collections::HashSet<String>| -> bool {
        let left: Vec<&String> = keys.iter().filter(|k| base_set.contains(k.as_str())).collect();
        let right: Vec<&String> = base_keys.iter().filter(|k| key_set.contains(k.as_str())).collect();
        left != right
    };

    let (first, first_keys, second, second_keys) =
        if reordered(&theirs_keys, &theirs_set) && !reordered(&mine_keys, &mine_set) {
            (t, theirs_keys, m, mine_keys)
        } else {
            (m, mine_keys, t, theirs_keys)
        };
    let removed: std::collections::HashSet<String> = base_keys
        .iter()
        .filter(|k| !theirs_set.contains(*k) || !mine_set.contains(*k))
        .cloned()
        .collect();
    let mut merged: Vec<serde_json::Value> = first
        .iter()
        .zip(first_keys.iter())
        .filter(|(_, k)| !removed.contains(k.as_str()))
        .map(|(v, _)| v.clone())
        .collect();
    let merged_set: std::collections::HashSet<String> =
        first_keys.iter().filter(|k| !removed.contains(k.as_str())).cloned().collect();
    let extras: Vec<serde_json::Value> = second
        .iter()
        .zip(second_keys.iter())
        .filter(|(_, k)| !merged_set.contains(k.as_str()) && !base_set.contains(k.as_str()))
        .map(|(v, _)| v.clone())
        .collect();
    merged.extend(extras);
    serde_json::Value::Array(merged)
}

fn rebase_record(base: &serde_json::Value, theirs: &serde_json::Value, mine: &serde_json::Value) -> serde_json::Value {
    let obj = |v: &serde_json::Value| v.as_object().cloned().unwrap_or_default();
    let b = obj(base);
    let t = obj(theirs);
    let m = obj(mine);
    let mut result = t.clone();
    let mut names: Vec<String> = b.keys().cloned().collect();
    for k in m.keys() {
        if !names.contains(k) {
            names.push(k.clone());
        }
    }
    for name in names {
        let in_base = b.contains_key(&name);
        let in_mine = m.contains_key(&name);
        if in_base != in_mine || (in_base && !same_json(&b[&name], &m[&name])) {
            if in_mine {
                result.insert(name.clone(), m[&name].clone());
            } else {
                result.remove(&name);
            }
        }
    }
    serde_json::Value::Object(result)
}

fn rebase_write(base: Option<&str>, theirs: Option<&str>, mine: Option<&str>) -> Option<String> {
    if theirs == base {
        return mine.map(|s| s.to_string());
    }
    let b = parse_json_container(base);
    let t = parse_json_container(theirs);
    let m = parse_json_container(mine);
    let shape_is_list = b.as_ref().or(t.as_ref()).or(m.as_ref()).map(|v| v.is_array());
    let Some(is_list) = shape_is_list else { return mine.map(|s| s.to_string()) };
    let unmergeable = [b.as_ref(), t.as_ref(), m.as_ref()].iter().any(|s| s.map(|v| v.is_array() != is_list).unwrap_or(false));
    if unmergeable {
        return mine.map(|s| s.to_string());
    }
    let empty = serde_json::Value::Null;
    let b_v = b.as_ref().unwrap_or(&empty);
    let t_v = t.as_ref().unwrap_or(&empty);
    let m_v = m.as_ref().unwrap_or(&empty);
    let rebased = if is_list {
        rebase_list(b_v, t_v, m_v)
    } else {
        rebase_record(b_v, t_v, m_v)
    };
    if mine.is_none() {
        let empty_len = rebased.as_array().map(|a| a.is_empty()).unwrap_or(false) || rebased.as_object().map(|o| o.is_empty()).unwrap_or(false);
        if empty_len {
            return None;
        }
    }
    Some(canonical_json(&rebased))
}

fn merge(
    current: &BTreeMap<String, String>,
    changes: &BTreeMap<String, Option<String>>,
    seed: bool,
    bases: Option<&BTreeMap<String, Option<String>>>,
) -> Result<BTreeMap<String, String>, PreferencesError> {
    let mut values = current.clone();
    for (key, value) in changes {
        if seed {
            // A client's first contact: fill what the store lacks, never overwrite or delete.
            if let Some(v) = value {
                values.entry(key.clone()).or_insert_with(|| v.clone());
            }
            continue;
        }
        match value {
            None => {
                values.remove(key);
            }
            Some(v) => {
                let next_value = match bases.and_then(|bs| bs.get(key)) {
                    Some(base) => rebase_write(base.as_deref(), values.get(key).map(|s| s.as_str()), Some(v)),
                    None => Some(v.clone()),
                };
                match next_value {
                    None => {
                        values.remove(key);
                    }
                    Some(nv) => {
                        if nv.len() > MAX_VALUE_CHARS {
                            return Err(PreferencesError::Invalid(format!("unsupported value for {key}")));
                        }
                        values.insert(key.clone(), nv);
                    }
                }
            }
        }
    }
    Ok(values)
}

/// Temp file + rename, so a reader never sees a half-written document.
fn atomic_write(path: &Path, doc: &serde_json::Value) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let data = serde_json::to_vec_pretty(doc).map_err(|e| e.to_string())?;
    fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Merge `changes` per key (`None` deletes) and return the resulting snapshot.
///
/// `seed=true` only adds the keys the store lacks. `bases` carries the last
/// value the caller knew for JSON list/record keys so concurrent writes
/// 3-way rebase atomically under the store lock.
pub fn write_preferences(
    changes: &BTreeMap<String, Option<String>>,
    seed: bool,
    bases: Option<&BTreeMap<String, Option<String>>>,
) -> Result<Snapshot, PreferencesError> {
    validate(changes)?;
    if let Some(b) = bases {
        validate(b)?;
    }
    let path = store_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let (lock_dir, token) = acquire_store_lock(&path)?;
    let result = (|| {
        let (current, corrupt) = read_store(&path)?;
        let values = merge(&current.values, changes, seed, bases)?;
        if values.len() > MAX_KEYS || values.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > MAX_TOTAL_CHARS {
            return Err(PreferencesError::Invalid("preferences store is full".into()));
        }
        if values == current.values && (current.exists || values.is_empty()) {
            return Ok(current);
        }
        let revision = current.revision + 1;
        let generation = current.generation.clone().unwrap_or_else(random_token);
        if !owns(&lock_dir, &token) {
            // Held past the stale limit and broken by another writer: replacing
            // the file now could drop the keys that writer merged meanwhile.
            return Err(PreferencesError::Busy("preferences store lock was taken over".into()));
        }
        if corrupt {
            // Kept aside, never silently replaced: it may hold preferences worth recovering.
            let ms = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let _ = fs::copy(&path, path.with_file_name(format!("{STORE_NAME}.corrupt-{ms}")));
        }
        let doc = serde_json::json!({
            "version": 1,
            "generation": generation,
            "revision": revision,
            "values": values,
        });
        atomic_write(&path, &doc).map_err(|e| PreferencesError::Busy(format!("preferences store is unreadable: {e}")))?;
        Ok(Snapshot { exists: true, revision, values, generation: Some(generation) })
    })();
    release(&lock_dir, &token);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_foreign_keys() {
        let mut m = BTreeMap::new();
        m.insert("other.key".to_string(), Some("v".to_string()));
        assert!(validate(&m).is_err());
        m.clear();
        m.insert("hermes.desktop.x".to_string(), Some("v".to_string()));
        assert!(validate(&m).is_ok());
    }

    #[test]
    fn merge_deletes_and_seeds() {
        let mut current = BTreeMap::new();
        current.insert("hermes.desktop.a".to_string(), "1".to_string());
        let mut changes = BTreeMap::new();
        changes.insert("hermes.desktop.a".to_string(), None);
        changes.insert("hermes.desktop.b".to_string(), Some("2".to_string()));
        let out = merge(&current, &changes, false, None).unwrap();
        assert_eq!(out.get("hermes.desktop.b").map(|s| s.as_str()), Some("2"));
        assert!(out.contains_key("hermes.desktop.a") == false);
        // seed never overwrites
        let mut seed_changes = BTreeMap::new();
        seed_changes.insert("hermes.desktop.b".to_string(), Some("9".to_string()));
        let seeded = merge(&out, &seed_changes, true, None).unwrap();
        assert_eq!(seeded.get("hermes.desktop.b").map(|s| s.as_str()), Some("2"));
    }

    #[test]
    fn rebase_list_merges_both_sides() {
        // base [a], theirs [a,b], mine [a,c] → both additions survive
        let base = serde_json::json!(["a"]);
        let theirs = serde_json::json!(["a", "b"]);
        let mine = serde_json::json!(["a", "c"]);
        let out = rebase_list(&base, &theirs, &mine);
        let arr = out.as_array().unwrap();
        assert!(arr.contains(&serde_json::json!("a")), "a kept: {out}");
        assert!(arr.contains(&serde_json::json!("b")), "b kept: {out}");
        assert!(arr.contains(&serde_json::json!("c")), "c kept: {out}");
        assert_eq!(arr.len(), 3);
        // exact order is hermes' (mine first, theirs' extras appended)
        assert_eq!(out, serde_json::json!(["a", "c", "b"]));
        // removal on one side wins: base [a,b], theirs [b] (removed a), mine [a,b]
        let base = serde_json::json!(["a", "b"]);
        let theirs = serde_json::json!(["b"]);
        let mine = serde_json::json!(["a", "b"]);
        let out = rebase_list(&base, &theirs, &mine);
        let arr = out.as_array().unwrap();
        assert!(!arr.contains(&serde_json::json!("a")), "a removed: {out}");
        assert!(arr.contains(&serde_json::json!("b")));
    }

    #[test]
    fn rebase_write_passthrough_and_record() {
        assert_eq!(rebase_write(None, None, Some("{\"a\":1}")), Some("{\"a\":1}".to_string()));
        // base==theirs → mine wins
        assert_eq!(rebase_write(Some("{\"a\":1}"), Some("{\"a\":1}"), Some("{\"a\":2}")), Some("{\"a\":2}".to_string()));
        // record rebase: mine adds a key theirs lacks
        let out = rebase_write(Some("{}"), Some("{}"), Some("{\"n\":1}")).unwrap();
        assert!(out.contains("\"n\":1"));
    }
}
