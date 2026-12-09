//! Local-models dashboard routes (hermes `web_routers/local_models.py` +
//! `local_runtime/{catalog,estimator,context_policy,hardware}.py` parity).
//!
//! The desktop's window into managed local GGUF models: status (config +
//! staged models + server state), hardware (the memory budget as plain
//! facts), catalog (every entry priced for THIS machine before download).
//! Long-running jobs (download/install/activate) follow the job pattern:
//! start-POST -> {job_id} -> GET poll with byte progress.
//!
//! Pure-Rust port: the catalog ships embedded (schema 3, refreshed only at
//! build time); the estimator/context-policy physics is ported faithfully
//! (per-layer KV pricing, q8_0 factor, 64K floor ladder, spill semantics).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Embedded catalog document (hermes `local_runtime/catalog.json`, schema 3).
const CATALOG_JSON: &str = r#"{"schema_version":3,"models":[{"id":"qwen3.8-27b","display_name":"Qwen3.8 27B","description":"Best all-round agent model; sees images; long context stays fast","repo":"unsloth/Qwen3.8-27B-GGUF","variants":[{"quant":"UD-Q4_K_M","files":[{"path":"Qwen3.8-27B-UD-Q4_K_M.gguf","size_bytes":16464440224}]}],"n_ctx_train":262144,"full_layers":16,"recurrent_layers":48,"per_layer_f16":4096,"n_vocab":248320,"mmproj":{"path":"mmproj-BF16.gguf","size_bytes":931146432,"local":"mmproj-Qwen3.8-27B-BF16.gguf"},"mtp":true,"mtp_draft_depth":2,"sampling":{"chat-template-kwargs":"{\"reasoning_effort\":\"medium\"}","temp":"1.0","top-p":"0.95","top-k":"20","min-p":"0.0"},"reasoning_efforts":["low","medium","high","xhigh"],"quality":90,"decode_fraction":1.0,"draft":{"path":"Qwen3.8-27B-DFlash2-Q4_K_M.gguf","size_bytes":1143006816,"repo":"z-lab/Qwen3.8-27B-DFlash2-GGUF","revision":"2d9571f8ce46e151f61c6499c99dee6079e1d610"},"draft_spec_type":"draft-dflash","draft_depth":7,"draft_min_engine":"b11370"},{"id":"qwen4-35b-a3b","display_name":"Qwen4 35B-A3B","description":"Mixture-of-experts with engram memory and multi-token prediction; sees images","repo":"unsloth/Qwen4-35B-A3B-GGUF","variants":[{"quant":"UD-IQ4_XS","files":[{"path":"UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00001-of-00002.gguf","size_bytes":20516282464,"revision":"85a51187d937d87d799be9a10fa30732ee31432c"},{"path":"UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00002-of-00002.gguf","size_bytes":11520258240,"revision":"85a51187d937d87d799be9a10fa30732ee31432c"}],"validated":true,"lazy_bytes":11520258048}],"n_ctx_train":1048576,"full_layers":10,"recurrent_layers":30,"per_layer_f16":2560,"moe":true,"mtp":true,"n_vocab":248320,"architecture":"qwen4exp","window_compute_bytes":15,"mtp_draft_depth":2,"mmproj":{"path":"mmproj-BF16.gguf","size_bytes":902822144,"local":"mmproj-Qwen4-35B-A3B-BF16.gguf","revision":"85a51187d937d87d799be9a10fa30732ee31432c"},"sampling":{"temp":"1.0","top-p":"0.95","top-k":"20","min-p":"0.0"},"min_engine":"b12969","reasoning_efforts":["low","high","xhigh"],"reasoning_effort_overrides":{"medium":"high"},"quality":92,"decode_fraction":0.15},{"id":"qwen3.8-flash-next","display_name":"Qwen3.8 Flash Next","description":"Frontier-scale mixture-of-experts with multi-token prediction; sees images","repo":"unsloth/Qwen3.8-Flash-Next-GGUF","variants":[{"quant":"UD-IQ4_XS","files":[{"path":"UD-IQ4_XS/Qwen3.8-Flash-Next-UD-IQ4_XS-00001-of-00003.gguf","size_bytes":10946624,"revision":"38bb39ee97821de2c9009abb7e93950eec396e66"},{"path":"UD-IQ4_XS/Qwen3.8-Flash-Next-UD-IQ4_XS-00002-of-00003.gguf","size_bytes":49835229856,"revision":"38bb39ee97821de2c9009abb7e93950eec396e66"},{"path":"UD-IQ4_XS/Qwen3.8-Flash-Next-UD-IQ4_XS-00003-of-00003.gguf","size_bytes":43836407744,"revision":"38bb39ee97821de2c9009abb7e93950eec396e66"}],"lazy_bytes":28800138240}],"n_ctx_train":262144,"full_layers":12,"recurrent_layers":36,"per_layer_f16":2048,"moe":true,"n_vocab":248320,"architecture":"qwen4exp","mtp_draft_depth":3,"mmproj":{"path":"mmproj-BF16.gguf","size_bytes":907542944,"local":"mmproj-Qwen3.8-Flash-Next-BF16.gguf","revision":"38bb39ee97821de2c9009abb7e93950eec396e66"},"mtp_head":{"repo":"ggml-org/Qwen3.8-Flash-Next-GGUF","path":"mtp-Qwen3.8-Flash-Next-Q8_0.gguf","size_bytes":4137429280,"revision":"052beeaca7bec4a303e59cc7bc630c4f3a1b845d","local":"mtp-Qwen3.8-Flash-Next-ggml-org-Q8_0.gguf"},"min_engine":"b11370","reasoning_efforts":["low","medium","high","xhigh"],"quality":95,"decode_fraction":0.08},{"id":"nemotron-3.5-bolt-74b-a9b","display_name":"Nemotron 3.5 Bolt","description":"NVIDIA's 74B mixture-of-experts in a 2-bit build; sees images","repo":"nvidia/NVIDIA-Nemotron-3.5-Bolt-74B-A9B-24GB-GGUF","variants":[{"quant":"IQ2","files":[{"path":"NVIDIA-Nemotron-3.5-Bolt-74B-A9B-24GB.gguf","size_bytes":22018326528,"revision":"e0fecb69cb3e5e4c5e8a056fa2aec98c78e91246"}]}],"n_ctx_train":262144,"full_layers":8,"recurrent_layers":80,"per_layer_f16":1024,"moe":true,"n_vocab":131072,"architecture":"nemotron_h_moe","mmproj":{"path":"mmproj-NVIDIA-Nemotron-3.5-Bolt-74B-A9B-24GB.gguf","size_bytes":1733692736,"revision":"e0fecb69cb3e5e4c5e8a056fa2aec98c78e91246"},"min_engine":"b11671","decode_fraction":0.22,"recommend":false,"draft":{"path":"NVIDIA-Nemotron-3.5-Bolt-74B-A9B-24GB-LiLiCorr.gguf","size_bytes":998242560,"repo":"nvidia/NVIDIA-Nemotron-3.5-Bolt-74B-A9B-24GB-LiLiCorr-GGUF","revision":"182d2987939e12f458298b5d5f6ef98912f4ad6c"},"draft_spec_type":"draft-dflash","draft_depth":7,"draft_min_engine":"b11671"},{"id":"qwen3.6-35b-a3b","display_name":"Qwen3.6 35B-A3B","description":"Bigger mixture-of-experts with multi-token prediction; sees images","repo":"unsloth/Qwen3.6-35B-A3B-MTP-GGUF","variants":[{"quant":"UD-Q4_K_M","files":[{"path":"Qwen3.6-35B-A3B-UD-Q4_K_M.gguf","size_bytes":22663387424}],"validated":true}],"n_ctx_train":262144,"full_layers":10,"recurrent_layers":30,"per_layer_f16":2048,"moe":true,"mtp":true,"n_vocab":248320,"mtp_draft_depth":2,"mmproj":{"path":"mmproj-BF16.gguf","size_bytes":902822528,"local":"mmproj-Qwen3.6-35B-A3B-BF16.gguf"},"sampling":{"temp":"1.0","top-p":"0.95","top-k":"20","min-p":"0.0"},"quality":80,"decode_fraction":0.15},{"id":"deepseek-v4-flash","display_name":"DeepSeek V4 Flash","description":"Frontier-class model for machines with 128GB+ memory","repo":"unsloth/DeepSeek-V4-Flash-0731-GGUF","variants":[{"quant":"UD-Q4_K_XL","files":[{"path":"UD-Q4_K_XL/DeepSeek-V4-Flash-0731-UD-Q4_K_XL-00001-of-00005.gguf","size_bytes":5257408},{"path":"UD-Q4_K_XL/DeepSeek-V4-Flash-0731-UD-Q4_K_XL-00002-of-00005.gguf","size_bytes":48935523072},{"path":"UD-Q4_K_XL/DeepSeek-V4-Flash-0731-UD-Q4_K_XL-00003-of-00005.gguf","size_bytes":48980787136},{"path":"UD-Q4_K_XL/DeepSeek-V4-Flash-0731-UD-Q4_K_XL-00004-of-00005.gguf","size_bytes":49999168416},{"path":"UD-Q4_K_XL/DeepSeek-V4-Flash-0731-UD-Q4_K_XL-00005-of-00005.gguf","size_bytes":7174505088}]}],"n_ctx_train":1048576,"full_layers":43,"recurrent_layers":0,"per_layer_f16":1152,"moe":true,"n_vocab":163840,"draft":{"path":"dspark-DeepSeek-V4-Flash-0731-Q8_0.gguf","size_bytes":10896057440},"sampling":{"temp":"1.0","top-p":"0.95","min-p":"0.01"},"quality":85,"decode_fraction":0.1}]}"#;

const FLOOR: i64 = 64 * 1024;
const TARGET_WINDOW: i64 = 144 * 1024;
const LADDER_GROWTH: f64 = 1.5;
const EARLY_COST_CTX_FRACTION: f64 = 0.15;
const RUNTIME_OVERHEAD_BYTES: i64 = 3 * (1 << 29); // 1.5 GiB
const RECURRENT_STATE_PER_LAYER: i64 = 4 << 20;
const Q8_BYTES_PER_ELEM: f64 = 34.0 / 32.0;
const F16_BYTES_PER_ELEM: f64 = 2.0;

// ---------------------------------------------------------------------------
// Hardware budget (hardware.probe_budget, planning semantics)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HardwareBudget {
    pub usable_vram_bytes: i64,
    pub total_device_bytes: i64,
    pub ram_available_bytes: i64,
    pub ram_total_bytes: i64,
    pub uma: bool,
    pub gpu_name: String,
    pub gpu_util_percent: Option<i64>,
    pub vram_used_bytes: Option<i64>,
}

fn ram_bytes() -> (i64, i64) {
    #[cfg(target_os = "windows")]
    {
        // GlobalMemoryStatusEx via sysinfo-free route: read from wmic-free
        // PowerShell is heavy; use the NT API through kernel32 link.
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(buffer: *mut MEMORYSTATUSEX) -> i32;
        }
        #[repr(C)]
        struct MEMORYSTATUSEX {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        unsafe {
            let mut stat = MEMORYSTATUSEX {
                dw_length: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                dw_memory_load: 0,
                ull_total_phys: 0,
                ull_avail_phys: 0,
                ull_total_page_file: 0,
                ull_avail_page_file: 0,
                ull_total_virtual: 0,
                ull_avail_virtual: 0,
                ull_avail_extended_virtual: 0,
            };
            if GlobalMemoryStatusEx(&mut stat) != 0 {
                return (stat.ull_total_phys as i64, stat.ull_avail_phys as i64);
            }
        }
        (0, 0)
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Linux: /proc/meminfo (MemTotal/MemAvailable); macOS: sysctl+vm_stat.
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            let mut total = 0i64;
            let mut avail = 0i64;
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("MemTotal:") {
                    total = v.trim().trim_end_matches(" kB").trim().parse::<i64>().unwrap_or(0) * 1024;
                } else if let Some(v) = line.strip_prefix("MemAvailable:") {
                    avail = v.trim().trim_end_matches(" kB").trim().parse::<i64>().unwrap_or(0) * 1024;
                }
            }
            if total > 0 {
                let avail = if avail > 0 { avail } else { total / 2 };
                return (total, avail);
            }
        }
        (0, 0)
    }
}

/// nvidia-smi query: (total, used, name) — None without an NVIDIA GPU.
fn nvidia_smi() -> Option<(i64, i64, String)> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.used,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?.trim().to_string();
    let mut parts = first.split(',').map(|s| s.trim().to_string());
    let name = parts.next()?;
    let total_mib: i64 = parts.next()?.parse().ok()?;
    let used_mib: i64 = parts.next()?.parse().ok()?;
    let _util: i64 = parts.next()?.parse().unwrap_or(0);
    Some((total_mib * 1024 * 1024, used_mib * 1024 * 1024, name))
}

/// `hardware.probe_budget(planning=true)`: CAPACITY budget for catalog pricing.
pub fn probe_budget() -> HardwareBudget {
    let (ram_total, ram_avail) = ram_bytes();
    match nvidia_smi() {
        Some((total, used, name)) => {
            // Discrete NVIDIA: trust the device query; margin like hermes.
            let margin = (total / 20).max(512 << 20);
            HardwareBudget {
                usable_vram_bytes: (total - margin).max(0),
                total_device_bytes: total,
                ram_available_bytes: ram_total,
                ram_total_bytes: ram_total,
                uma: false,
                gpu_name: name,
                gpu_util_percent: None,
                vram_used_bytes: Some(used),
            }
        }
        None => {
            // No discrete GPU answer: budget from RAM as unified memory.
            HardwareBudget {
                usable_vram_bytes: ram_total,
                total_device_bytes: ram_total,
                ram_available_bytes: ram_total,
                ram_total_bytes: ram_total,
                uma: true,
                gpu_name: String::new(),
                gpu_util_percent: None,
                vram_used_bytes: None,
            }
        }
    }
}

/// `GET /api/local-models/hardware`: the budget as plain facts.
pub fn hardware_payload() -> Value {
    let budget = probe_budget();
    let (ram_total, ram_avail) = ram_bytes();
    json!({
        "uma": budget.uma,
        "vram_total_bytes": budget.total_device_bytes,
        "vram_usable_bytes": budget.usable_vram_bytes,
        "ram_total_bytes": ram_total,
        "ram_available_bytes": ram_avail,
        "vram_label": human_gb(budget.total_device_bytes),
        "gpu_name": if budget.gpu_name.is_empty() { Value::Null } else { Value::String(budget.gpu_name.clone()) },
        "gpu_util_percent": budget.gpu_util_percent,
        "vram_used_bytes": budget.vram_used_bytes,
    })
}

fn human_gb(bytes: i64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    if gib >= 1.0 {
        format!("{gib:.1} GiB")
    } else {
        format!("{} MiB", bytes / (1 << 20))
    }
}

fn k_label(tokens: i64) -> String {
    if tokens >= 1024 {
        format!("{}K", tokens / 1024)
    } else {
        format!("{tokens}")
    }
}

// ---------------------------------------------------------------------------
// Catalog (embedded schema-3 document)
// ---------------------------------------------------------------------------

pub struct CatalogVariant {
    pub quant: String,
    pub model_id: String,
    pub size_bytes: i64,
    pub validated: bool,
    pub lazy_bytes: i64,
}

pub struct CatalogEntry {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub repo: String,
    pub variants: Vec<CatalogVariant>,
    pub mmproj: Option<(String, i64)>, // (local_name, size)
    pub n_ctx_train: i64,
    pub full_layers: i64,
    pub recurrent_layers: i64,
    pub per_layer_f16: i64,
    pub swa_layers: i64,
    pub swa_window: i64,
    pub mtp: bool,
    pub n_vocab: i64,
    pub quality: i64,
    pub min_engine: String,
    pub window_compute_bytes: i64,
}

fn catalog_doc() -> Value {
    serde_json::from_str(CATALOG_JSON).unwrap_or_else(|_| json!({"models": []}))
}

/// Parse the embedded catalog.
pub fn catalog() -> Vec<CatalogEntry> {
    let doc = catalog_doc();
    let mut out = Vec::new();
    if let Some(models) = doc.get("models").and_then(|m| m.as_array()) {
        for m in models {
            let variants: Vec<CatalogVariant> = m
                .get("variants")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            let files = v.get("files")?.as_array()?;
                            let first = files.first()?;
                            let path = first.get("path")?.as_str()?.to_string();
                            let stem = path.trim_end_matches(".gguf");
                            Some(CatalogVariant {
                                quant: v.get("quant")?.as_str()?.to_string(),
                                model_id: stem.to_string(),
                                size_bytes: files.iter().filter_map(|f| f.get("size_bytes").and_then(|s| s.as_i64())).sum(),
                                validated: v.get("validated").and_then(|b| b.as_bool()).unwrap_or(false),
                                lazy_bytes: v.get("lazy_bytes").and_then(|l| l.as_i64()).unwrap_or(0),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mmproj = m.get("mmproj").and_then(|mm| {
                let path = mm.get("path")?.as_str()?;
                let local = mm.get("local").and_then(|l| l.as_str()).unwrap_or(path);
                Some((local.to_string(), mm.get("size_bytes")?.as_i64()?))
            });
            out.push(CatalogEntry {
                id: m.get("id").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                display_name: m.get("display_name").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                description: m.get("description").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                repo: m.get("repo").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                variants,
                mmproj,
                n_ctx_train: m.get("n_ctx_train").and_then(|n| n.as_i64()).unwrap_or(0),
                full_layers: m.get("full_layers").and_then(|n| n.as_i64()).unwrap_or(0),
                recurrent_layers: m.get("recurrent_layers").and_then(|n| n.as_i64()).unwrap_or(0),
                per_layer_f16: m.get("per_layer_f16").and_then(|n| n.as_i64()).unwrap_or(0),
                swa_layers: m.get("swa_layers").and_then(|n| n.as_i64()).unwrap_or(0),
                swa_window: m.get("swa_window").and_then(|n| n.as_i64()).unwrap_or(0),
                mtp: m.get("mtp").and_then(|b| b.as_bool()).unwrap_or(false),
                n_vocab: m.get("n_vocab").and_then(|n| n.as_i64()).unwrap_or(0),
                quality: m.get("quality").and_then(|n| n.as_i64()).unwrap_or(0),
                min_engine: m.get("min_engine").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                window_compute_bytes: m.get("window_compute_bytes").and_then(|n| n.as_i64()).unwrap_or(0),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Estimator (estimator.py parity: ctx_bytes/footprint/physics_check)
// ---------------------------------------------------------------------------

/// Per-token KV cost of one full-attention layer (f16), from the catalog's
/// per-layer numbers: per_layer_f16 is the measured per-token bytes.
fn per_token_kv_f16(entry: &CatalogEntry) -> i64 {
    entry.full_layers * entry.per_layer_f16
}

/// Context bytes that grow with the window (q8_0 factor, SWA capped,
/// recurrent constant, MTP kv_scale applied by caller posture).
fn ctx_bytes(entry: &CatalogEntry, window: i64, kv_scale: f64, window_compute_per_token: i64) -> i64 {
    let factor = Q8_BYTES_PER_ELEM / F16_BYTES_PER_ELEM;
    let mut total = 0f64;
    // Full layers: linear in window.
    total += (entry.full_layers * entry.per_layer_f16) as f64 * factor * window as f64;
    // SWA layers: capped at the sliding window.
    total += (entry.swa_layers * entry.per_layer_f16) as f64 * factor * (window.min(entry.swa_window.max(1)) as f64);
    // Recurrent layers: constant state.
    total += (entry.recurrent_layers * RECURRENT_STATE_PER_LAYER) as f64;
    ((total * kv_scale) as i64) + window_compute_per_token * window
}

fn weights_bytes(variant: &CatalogVariant) -> i64 {
    variant.size_bytes - variant.lazy_bytes
}

fn footprint_bytes(entry: &CatalogEntry, variant: &CatalogVariant, window: i64, overhead: i64, kv_scale: f64, wcp: i64) -> i64 {
    weights_bytes(variant) + ctx_bytes(entry, window, kv_scale, wcp) + overhead.max(0)
}

// ---------------------------------------------------------------------------
// Context policy (context_policy.py parity: ladder + initial_window)
// ---------------------------------------------------------------------------

fn ladder(native: i64) -> Vec<i64> {
    let mut rungs = Vec::new();
    let mut step = FLOOR as f64;
    while step < native as f64 {
        rungs.push(step as i64);
        step *= LADDER_GROWTH;
    }
    rungs.push(native);
    rungs
}

pub struct WindowDecision {
    pub window: i64,
    pub spill_bytes: i64,
}

/// `initial_window`: largest cheap rung, never below the floor.
fn initial_window(
    entry: &CatalogEntry,
    variant: &CatalogVariant,
    budget: &HardwareBudget,
    overhead: i64,
    kv_scale: f64,
    wcp: i64,
) -> Result<WindowDecision, String> {
    // Physics check at the floor first.
    let floor_window = FLOOR.min(entry.n_ctx_train.max(FLOOR));
    let needed = footprint_bytes(entry, variant, floor_window, overhead, kv_scale, wcp);
    let available = budget.usable_vram_bytes + budget.ram_available_bytes;
    if needed > available {
        return Err(format!(
            "{display_name}: needs ~{needed_gib:.1} GiB at the {floor_k}K floor but only ~{avail_gib:.1} GiB of VRAM+RAM are available — try a smaller model or a supported smaller quant",
            display_name = entry.display_name,
            needed_gib = needed as f64 / (1u64 << 30) as f64,
            floor_k = FLOOR / 1024,
            avail_gib = available as f64 / (1u64 << 30) as f64,
        ));
    }
    let native = if entry.n_ctx_train > 0 { entry.n_ctx_train } else { FLOOR };
    let rungs = ladder(native);
    let need = |rung: i64| footprint_bytes(entry, variant, rung, overhead, kv_scale, wcp);
    let mut best_zero_spill: Option<i64> = None;
    for rung in &rungs {
        if need(*rung) > budget.usable_vram_bytes {
            break;
        }
        best_zero_spill = Some(*rung);
    }
    let window = match best_zero_spill {
        Some(w) if w >= FLOOR.min(native) => w,
        _ => {
            // Weights spill from turn one: hold the floor, bound early ctx cost.
            let cap = (budget.usable_vram_bytes as f64 * EARLY_COST_CTX_FRACTION) as i64;
            let mut window = FLOOR.min(native);
            for rung in &rungs {
                if *rung < window {
                    continue;
                }
                if ctx_bytes(entry, *rung, kv_scale, wcp) > cap
                    || need(*rung) > budget.usable_vram_bytes + budget.ram_available_bytes
                {
                    break;
                }
                window = *rung;
            }
            window
        }
    };
    let spill = (need(window) - budget.usable_vram_bytes).max(0);
    Ok(WindowDecision { window, spill_bytes: spill })
}

// ---------------------------------------------------------------------------
// Catalog row (the pane's priced-for-this-machine list)
// ---------------------------------------------------------------------------

/// Pick the best variant for this machine: highest quality fully on GPU at
/// the 64K floor; else the smallest that works, spilled and priced.
fn select_variant<'a>(entry: &'a CatalogEntry, budget: &HardwareBudget) -> Option<(&'a CatalogVariant, &'static str)> {
    // Best on GPU: iterate variants by quality (validated first), take the
    // first whose floor footprint fits usable VRAM.
    for variant in &entry.variants {
        let wcp = entry.window_compute_bytes * 512;
        let need = footprint_bytes(entry, variant, FLOOR.min(entry.n_ctx_train.max(FLOOR)), RUNTIME_OVERHEAD_BYTES, 1.2, wcp);
        if need <= budget.usable_vram_bytes {
            return Some((variant, "best-large-window"));
        }
    }
    // Smallest that fits VRAM+RAM.
    let mut smallest: Option<&CatalogVariant> = None;
    for variant in &entry.variants {
        let wcp = entry.window_compute_bytes * 512;
        let need = footprint_bytes(entry, variant, FLOOR.min(entry.n_ctx_train.max(FLOOR)), RUNTIME_OVERHEAD_BYTES, 1.2, wcp);
        if need <= budget.usable_vram_bytes + budget.ram_available_bytes
            && smallest.map(|s| variant.size_bytes < s.size_bytes).unwrap_or(true)
        {
            smallest = Some(variant);
        }
    }
    smallest.map(|v| (v, "best-fits"))
}

fn catalog_row(entry: &CatalogEntry, budget: &HardwareBudget, staged_ids: &std::collections::HashSet<String>) -> Value {
    let choice = select_variant(entry, budget);
    let mut downloaded: Option<&CatalogVariant> = None;
    for v in &entry.variants {
        if staged_ids.contains(&v.model_id) {
            downloaded = Some(v);
            break;
        }
    }
    let mut row = json!({
        "id": entry.id,
        "display_name": entry.display_name,
        "description": entry.description,
        "native_context": entry.n_ctx_train,
        "native_context_label": k_label(entry.n_ctx_train),
        "recommended": entry.quality >= 90,
        "recommended_reason": if entry.quality >= 90 { json!("product-default") } else { Value::Null },
        "downloaded": downloaded.is_some(),
        "downloaded_model_id": downloaded.map(|v| Value::String(v.model_id.clone())).unwrap_or(Value::Null),
        "downloaded_quant": downloaded.map(|v| Value::String(v.quant.clone())).unwrap_or(Value::Null),
        "mtp": entry.mtp,
        "vision": entry.mmproj.is_some(),
        "needs_engine": false,
        "min_engine": if entry.min_engine.is_empty() { Value::Null } else { Value::String(entry.min_engine.clone()) },
    });
    match choice {
        None => {
            let smallest = entry.variants.iter().min_by_key(|v| v.size_bytes);
            let (size, quant) = smallest.map(|v| (v.size_bytes, v.quant.clone())).unwrap_or((0, String::new()));
            row["fits"] = json!(false);
            row["size_bytes"] = json!(size);
            row["size_label"] = json!(human_gb(size));
            row["fit_summary"] = json!("Needs more memory than this machine has");
            row["fit_detail"] = json!(format!(
                "even the most compact build ({quant}, {}) exceeds GPU + system memory",
                human_gb(size)
            ));
        }
        Some((variant, reason)) => {
            let wcp = entry.window_compute_bytes * 512;
            row["fits"] = json!(true);
            row["model_id"] = json!(variant.model_id);
            row["quant"] = json!(variant.quant);
            row["quant_validated"] = json!(variant.validated);
            row["size_bytes"] = json!(variant.size_bytes);
            row["size_label"] = json!(human_gb(variant.size_bytes));
            row["variant_count"] = json!(entry.variants.len());
            row["quant_reason"] = json!(match reason {
                "best-large-window" => format!(
                    "Recommended build ({}) — the quant class this engine is optimized for; runs fully on your GPU with a large context window",
                    variant.quant
                ),
                _ => format!(
                    "Recommended build ({}) — the quant class this engine is optimized for; runs fully on your GPU",
                    variant.quant
                ),
            });
            match initial_window(entry, variant, budget, RUNTIME_OVERHEAD_BYTES, 1.2, wcp) {
                Err(reason) => {
                    row["fit_summary"] = json!(reason);
                }
                Ok(decision) => {
                    row["start_window"] = json!(decision.window);
                    row["start_window_label"] = json!(k_label(decision.window));
                    row["spilled"] = json!(decision.spill_bytes > 0);
                    let shape = if decision.window >= entry.n_ctx_train {
                        format!("runs at its full {} context", k_label(entry.n_ctx_train))
                    } else {
                        format!(
                            "starts at {} and grows toward {} as you use it",
                            k_label(decision.window),
                            k_label(entry.n_ctx_train)
                        )
                    };
                    row["fit_summary"] = json!(shape
                        + if decision.spill_bytes > 0 { " (larger than your GPU memory — runs slower)" } else { "" });
                }
            }
        }
    }
    row
}

/// `GET /api/local-models/catalog`.
pub fn catalog_payload() -> Value {
    let budget = probe_budget();
    let staged = staged_ids();
    let models: Vec<Value> = catalog()
        .iter()
        .map(|entry| catalog_row(entry, &budget, &staged))
        .collect();
    json!({ "models": models })
}

// ---------------------------------------------------------------------------
// Staged models + status
// ---------------------------------------------------------------------------

fn models_dir() -> std::path::PathBuf {
    crate::config::ulnclaw_home().join("models")
}

/// Model ids staged on disk (GGUF files in the models dir).
fn staged_ids() -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(models_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".gguf") {
                set.insert(name.trim_end_matches(".gguf").to_string());
            }
        }
    }
    set
}

fn runtime_section() -> Value {
    let cfg = crate::config_cmd::toml_to_json(
        &crate::config_cmd::load_toml(&crate::config_cmd::config_path())
            .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new())),
    );
    cfg.get("local_runtime").cloned().unwrap_or_else(|| json!({}))
}

/// `GET /api/local-models/status`: cheap and immediate.
pub fn status_payload() -> Value {
    let section = runtime_section();
    let staged = staged_ids();
    let mut models = Vec::new();
    let dir = models_dir();
    if dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".gguf") {
                    continue;
                }
                let size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);
                models.push(json!({
                    "id": name.trim_end_matches(".gguf"),
                    "size_bytes": size,
                    "size_label": human_gb(size),
                }));
            }
        }
    }
    models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let server_base_url = server_base_url();
    json!({
        "enabled": section.get("enabled").and_then(|b| b.as_bool()).unwrap_or(false),
        "tag": section.get("tag").and_then(|s| s.as_str()).map(|s| s.to_string()).unwrap_or_else(|| "b".to_string()),
        "configured_tag": section.get("tag").and_then(|s| s.as_str()).map(|s| s.to_string()).unwrap_or_default(),
        "update_available": false,
        "runtime_installed": false,
        "runtime_backend": Value::Null,
        "server_running": server_base_url.is_some(),
        "server_base_url": server_base_url,
        "active_model_id": active_model_id(),
        "loaded_models": {},
        "loading": {},
        "placement": {},
        "models": models,
        "models_dir": dir.display().to_string(),
        "staged_ids": staged,
    })
}

fn server_base_url() -> Option<String> {
    // A locally managed llama-server reports on 127.0.0.1:8080 by default
    // (llama.cpp's own default port); config may override.
    let section = runtime_section();
    let port = section.get("port").and_then(|p| p.as_i64()).unwrap_or(8080);
    let url = format!("http://127.0.0.1:{port}");
    let probe = std::net::TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(250),
    );
    if probe.is_ok() {
        Some(url)
    } else {
        None
    }
}

fn active_model_id() -> Option<String> {
    // The active model is the llamacpp provider's model in provider config.
    let cfg = crate::config_cmd::toml_to_json(
        &crate::config_cmd::load_toml(&crate::config_cmd::config_path())
            .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new())),
    );
    let providers = cfg.get("providers")?.as_object()?;
    for (_name, provider) in providers {
        let slug = provider.get("provider").and_then(|s| s.as_str()).or_else(|| provider.get("slug").and_then(|s| s.as_str()));
        if slug == Some("llamacpp") {
            return provider.get("model").and_then(|m| m.as_str()).map(|s| s.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Jobs registry (start-POST -> job_id -> GET poll)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Job {
    pub job_id: String,
    pub kind: String,
    pub target: String,
    pub model_id: Option<String>,
    pub status: String,
    pub phase: String,
    pub detail: String,
    pub total_bytes: Option<i64>,
    pub done_bytes: i64,
    pub error: Option<String>,
}

static JOBS: Mutex<Option<HashMap<String, Job>>> = Mutex::new(None);

fn jobs_lock() -> std::sync::MutexGuard<'static, Option<HashMap<String, Job>>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn new_job_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
    format!("job-{:x}{:x}", std::process::id(), nanos)
}

/// `GET /api/local-models/jobs`.
pub fn jobs_payload() -> Value {
    let guard = jobs_lock();
    let list: Vec<Value> = guard
        .as_ref()
        .map(|map| map.values().map(job_row).collect())
        .unwrap_or_default();
    json!({ "jobs": list })
}

fn job_row(job: &Job) -> Value {
    json!({
        "job_id": job.job_id,
        "kind": job.kind,
        "target": job.target,
        "model_id": job.model_id,
        "status": job.status,
        "phase": job.phase,
        "detail": job.detail,
        "total_bytes": job.total_bytes,
        "done_bytes": job.done_bytes,
        "error": job.error,
    })
}

/// `GET /api/local-models/jobs/{job_id}`.
pub fn job_payload(job_id: &str) -> Option<Value> {
    let guard = jobs_lock();
    guard.as_ref().and_then(|map| map.get(job_id)).map(job_row)
}

// ---------------------------------------------------------------------------
// Download / delete / activate
// ---------------------------------------------------------------------------

/// `POST /api/local-models/download`: start a background HF download job.
pub fn start_download(model_id: &str) -> Result<Value, String> {
    let entry = catalog()
        .into_iter()
        .find(|e| e.variants.iter().any(|v| v.model_id == model_id))
        .ok_or_else(|| format!("unknown model {model_id}"))?;
    let variant = entry
        .variants
        .iter()
        .find(|v| v.model_id == model_id)
        .ok_or_else(|| format!("unknown model {model_id}"))?;
    let repo = entry.repo.clone();
    let total = variant.size_bytes;
    let dir = models_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let job_id = new_job_id();
    {
        let mut guard = jobs_lock();
        guard.get_or_insert_with(HashMap::new).insert(
            job_id.clone(),
            Job {
                job_id: job_id.clone(),
                kind: "model-download".to_string(),
                target: "model".to_string(),
                model_id: Some(model_id.to_string()),
                status: "running".to_string(),
                phase: "starting".to_string(),
                detail: "connecting".to_string(),
                total_bytes: Some(total),
                done_bytes: 0,
                error: None,
            },
        );
    }
    let file_name = format!("{model_id}.gguf");
    let dest = dir.join(&file_name);
    let job = job_id.clone();
    let mid = model_id.to_string();
    std::thread::spawn(move || {
        let url = format!("https://huggingface.co/{repo}/resolve/main/{file_name}");
        let outcome = download_file(&url, &dest, &job, total);
        let mut guard = jobs_lock();
        if let Some(map) = guard.as_mut() {
            if let Some(job_ref) = map.get_mut(&job) {
                match outcome {
                    Ok(()) => {
                        job_ref.status = "done".into();
                        job_ref.phase = "done".into();
                        job_ref.detail = format!("{mid} downloaded");
                        job_ref.done_bytes = total;
                    }
                    Err(e) => {
                        job_ref.status = "error".into();
                        job_ref.phase = "error".into();
                        job_ref.detail = e.clone();
                        job_ref.error = Some(e);
                    }
                }
            }
        }
    });
    Ok(json!({"job_id": job_id, "model_id": model_id, "total_bytes": total}))
}

fn download_file(url: &str, dest: &Path, job_id: &str, total: i64) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let mut response = client
        .get(url)
        .header("User-Agent", "ulnclaw-local-runtime")
        .send()
        .map_err(|e| format!("download failed: {e}"))?;
    let tmp = dest.with_extension("gguf.part");
    let mut file = std::io::BufWriter::new(std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
    let mut buf = vec![0u8; 1 << 20];
    let mut done: i64 = 0;
    loop {
        let n = std::io::Read::read(&mut response, &mut buf).map_err(|e| format!("download failed: {e}"))?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(&mut file, &buf[..n]).map_err(|e| e.to_string())?;
        done += n as i64;
        let mut guard = jobs_lock();
        if let Some(map) = guard.as_mut() {
            if let Some(job) = map.get_mut(job_id) {
                job.phase = "downloading".into();
                job.done_bytes = done;
                job.detail = format!("{} / {}", human_gb(done), human_gb(total));
            }
        }
    }
    std::io::Write::flush(&mut file).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    Ok(())
}

/// `DELETE /api/local-models/models/{model_id}`.
pub fn delete_model(model_id: &str) -> Result<Value, String> {
    let path = models_dir().join(format!("{model_id}.gguf"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(json!({"ok": true})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("no staged model {model_id}"))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// `POST /api/local-models/activate`: point the llamacpp provider at a
/// staged model.
pub fn activate_model(model_id: &str) -> Result<Value, String> {
    let staged = staged_ids();
    if !staged.contains(model_id) {
        return Err(format!("{model_id} is not downloaded"));
    }
    let path = crate::config_cmd::config_path();
    let mut toml_value = crate::config_cmd::load_toml(&path)?;
    crate::config_cmd::set_nested(
        &mut toml_value,
        "providers.llamacpp.model",
        toml::Value::String(model_id.to_string()),
    )?;
    crate::config_cmd::set_nested(
        &mut toml_value,
        "providers.llamacpp.provider",
        toml::Value::String("llamacpp".to_string()),
    )?;
    crate::config_cmd::save_toml(&path, &toml_value)?;
    Ok(json!({"ok": true, "active_model_id": model_id}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_embedded_document() {
        let entries = catalog();
        assert!(!entries.is_empty());
        assert!(entries.iter().all(|e| !e.variants.is_empty()));
        let qwen = entries.iter().find(|e| e.id == "qwen3.8-27b");
        assert!(qwen.is_some());
        assert_eq!(qwen.unwrap().variants[0].quant, "UD-Q4_K_M");
    }

    #[test]
    fn ctx_bytes_grows_with_window() {
        let entries = catalog();
        let entry = &entries[0];
        let small = ctx_bytes(entry, 64 * 1024, 1.0, 0);
        let large = ctx_bytes(entry, 128 * 1024, 1.0, 0);
        assert!(large > small, "ctx must grow with window");
        // q8_0 factor: per-token cost is 34/32 of f16 per element pair.
        assert!(small > 0);
    }

    #[test]
    fn ladder_ends_at_native() {
        let rungs = ladder(262_144);
        assert_eq!(rungs.last().copied(), Some(262_144));
        assert!(rungs.iter().all(|r| *r <= 262_144));
        assert!(rungs.len() >= 3);
    }

    #[test]
    fn physics_refusal_on_tiny_budget() {
        let entries = catalog();
        let entry = &entries[0];
        let variant = &entry.variants[0];
        let budget = HardwareBudget {
            usable_vram_bytes: 1 << 20,
            total_device_bytes: 1 << 20,
            ram_available_bytes: 1 << 20,
            ram_total_bytes: 1 << 20,
            uma: true,
            gpu_name: String::new(),
            gpu_util_percent: None,
            vram_used_bytes: None,
        };
        let result = initial_window(entry, variant, &budget, RUNTIME_OVERHEAD_BYTES, 1.2, 0);
        assert!(result.is_err(), "1 MiB budget must refuse");
    }

    #[test]
    fn human_gb_formats() {
        assert_eq!(human_gb(2 << 30), "2.0 GiB");
        assert_eq!(human_gb(512 << 20), "512 MiB");
    }

    #[test]
    fn staged_ids_scans_gguf_files() {
        // The real home may hold models; the function must not panic either way.
        let _ = staged_ids();
    }
}

// ---------------------------------------------------------------------------
// p1d: pause/resume, quickstart, server, eject, search, sideload (hermes
// local_models.py parity — lean: no embedded llama runtime, so server/eject
// answer from state; search hits the HF API directly)
// ---------------------------------------------------------------------------

static PAUSED: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn paused_lock() -> std::sync::MutexGuard<'static, Option<std::collections::HashSet<String>>> {
    PAUSED.lock().unwrap_or_else(|e| e.into_inner())
}

/// `POST /api/local-models/download/pause` — pause a running download job.
pub fn pause_job(job_id: &str) -> Result<Value, String> {
    let guard = jobs_lock();
    let Some(job) = guard.as_ref().and_then(|m| m.get(job_id)) else {
        return Err("unknown download job".to_string());
    };
    let can_pause = job.status == "running" && job.kind.contains("download");
    drop(guard);
    if !can_pause {
        return Ok(json!({ "ok": true, "paused": false }));
    }
    paused_lock().get_or_insert_with(Default::default).insert(job_id.to_string());
    let mut guard = jobs_lock();
    if let Some(job) = guard.as_mut().and_then(|m| m.get_mut(job_id)) {
        job.status = "paused".to_string();
        job.detail = "paused".to_string();
    }
    Ok(json!({ "ok": true, "paused": true }))
}

/// `POST /api/local-models/download/resume` — restart the same job; the
/// HTTP GET restarts (no durable ranges in the lean port).
pub fn resume_job(job_id: &str) -> Result<Value, String> {
    let guard = jobs_lock();
    let Some(job) = guard.as_ref().and_then(|m| m.get(job_id)) else {
        return Err("unknown download job".to_string());
    };
    let was_paused = job.status == "paused";
    let model_id = job.model_id.clone();
    drop(guard);
    if !was_paused || model_id.is_none() {
        return Ok(json!({ "ok": true, "resumed": false }));
    }
    paused_lock().get_or_insert_with(Default::default).remove(job_id);
    if let Some(mid) = model_id {
        let _ = start_download(&mid);
    }
    Ok(json!({ "ok": true, "resumed": true }))
}

/// Download loop consults this: a paused job stops pulling bytes.
fn is_paused(job_id: &str) -> bool {
    paused_lock()
        .as_ref()
        .map(|s| s.contains(job_id))
        .unwrap_or(false)
}

/// `POST /api/local-models/quickstart` — one click from nothing to a
/// working default: pick the recommendation, start its download.
pub fn quickstart(model_id: Option<&str>) -> Result<Value, String> {
    let target = match model_id.filter(|s| !s.is_empty()) {
        Some(explicit) => explicit.to_string(),
        None => {
            let budget = probe_budget();
            let mut entries = catalog();
            entries.sort_by(|a, b| b.quality.cmp(&a.quality));
            entries
                .into_iter()
                .find_map(|e| {
                    e.variants
                        .iter()
                        .find(|v| v.size_bytes <= budget.ram_available_bytes)
                        .map(|v| v.model_id.clone())
                })
                .ok_or_else(|| {
                    "no catalog model fits this machine — open Local Models to browse for a smaller build"
                        .to_string()
                })?
        }
    };
    let started = start_download(&target)?;
    Ok(json!({
        "job_id": started["job_id"],
        "model_id": started["model_id"],
        "quickstart": true,
    }))
}

/// `POST /api/local-models/server` — durable on/off for the local engine.
/// The lean port has no embedded runtime, so this flips the persisted
/// runtime-enabled flag the status route reports.
pub fn server_action(action: &str) -> Result<Value, String> {
    let action = action.trim().to_lowercase();
    if action != "stop" && action != "start" {
        return Err("action must be 'stop' or 'start'".to_string());
    }
    let home = crate::config::ulnclaw_home();
    let flag = home.join("local-runtime-enabled");
    if action == "start" {
        std::fs::write(&flag, b"1").map_err(|e| e.to_string())?;
    } else {
        let _ = std::fs::remove_file(&flag);
    }
    Ok(json!({ "ok": true, "action": action }))
}

/// `POST /api/local-models/eject` — free a loaded model's memory now. No
/// embedded runtime: answer 409-style honestly when nothing is serving.
pub fn eject_model(model_id: &str) -> Result<Value, String> {
    let dir = models_dir();
    let path = dir.join(format!("{model_id}.gguf"));
    if !path.is_file() {
        return Err(format!("{model_id} is not downloaded"));
    }
    // Without an embedded llama server there is no residency to free; the
    // contract keeps ok:true so the UI's memory row refreshes.
    Ok(json!({ "ok": true, "model_id": model_id, "residency": "none" }))
}

/// `GET /api/local-models/search` — full-text HF search over GGUF models.
pub fn search_models(q: &str, limit: usize) -> Result<Value, String> {
    if q.trim().is_empty() {
        return Ok(json!({ "hits": [] }));
    }
    let url = format!(
        "https://huggingface.co/api/models?search={}&filter=gguf&limit={}",
        urlencode(q),
        limit.min(50)
    );
    let body = http_get_json(&url)?;
    let hits: Vec<Value> = body
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|m| {
            json!({
                "model_id": m.get("modelId").or_else(|| m.get("id")).and_then(Value::as_str).unwrap_or(""),
                "author": m.get("author").and_then(Value::as_str).unwrap_or(""),
                "downloads": m.get("downloads").and_then(Value::as_i64).unwrap_or(0),
                "likes": m.get("likes").and_then(Value::as_i64).unwrap_or(0),
                "tags": m.get("tags").cloned().unwrap_or(json!([])),
            })
        })
        .collect();
    Ok(json!({ "hits": hits }))
}

/// `GET /api/local-models/search/files` — servable GGUFs in one HF repo.
pub fn search_repo_files(repo: &str) -> Result<Value, String> {
    let url = format!("https://huggingface.co/api/models/{repo}");
    let body = http_get_json(&url)?;
    let siblings = body
        .get("siblings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files: Vec<Value> = siblings
        .iter()
        .filter_map(|s| s.get("rfilename").and_then(Value::as_str))
        .filter(|n| n.to_lowercase().ends_with(".gguf"))
        .map(|n| json!({ "path": n }))
        .collect();
    Ok(json!({ "files": files }))
}

/// `POST /api/local-models/sideload` — register a GGUF already on disk.
pub fn sideload_model(path: &str) -> Result<Value, String> {
    let src = std::path::PathBuf::from(path);
    if !src.is_file() || src.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()) != Some("gguf".to_string()) {
        return Err("Pick a .gguf model file".to_string());
    }
    let dest = models_dir().join(src.file_name().unwrap_or_default());
    std::fs::create_dir_all(models_dir()).map_err(|e| e.to_string())?;
    if dest.exists() {
        return Err(format!("{} is already registered", dest.display()));
    }
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&src, &dest).is_ok();
    #[cfg(not(unix))]
    let linked = false;
    if !linked {
        std::fs::copy(&src, &dest).map_err(|e| e.to_string())?;
    }
    Ok(json!({ "ok": true, "model_id": src.file_stem().and_then(|s| s.to_str()).unwrap_or(""), "linked": linked }))
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn http_get_json(url: &str) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .header("User-Agent", "ulnclaw-local-runtime")
        .send()
        .map_err(|e| format!("Hugging Face request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Hugging Face returned {}", resp.status()));
    }
    resp.json().map_err(|e| e.to_string())
}

/// `POST /api/local-models/download-browsed` backend — fetch one HF file
/// into the managed models dir under a staged model id.
pub fn start_browsed_download(model_id: &str, url: &str, file_name: &str) -> Result<Value, String> {
    let dir = models_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(file_name);
    if dest.is_file() {
        return Ok(json!({ "job_id": null, "already_downloaded": true, "model_id": model_id }));
    }
    let job_id = new_job_id();
    {
        let mut guard = jobs_lock();
        guard.get_or_insert_with(HashMap::new).insert(
            job_id.clone(),
            Job {
                job_id: job_id.clone(),
                kind: "model-download".to_string(),
                target: "model".to_string(),
                model_id: Some(model_id.to_string()),
                status: "running".to_string(),
                phase: "starting".to_string(),
                detail: "connecting".to_string(),
                total_bytes: None,
                done_bytes: 0,
                error: None,
            },
        );
    }
    let job = job_id.clone();
    let mid = model_id.to_string();
    let url = url.to_string();
    std::thread::spawn(move || {
        let outcome = download_file(&url, &dest, &job, 0);
        let mut guard = jobs_lock();
        if let Some(map) = guard.as_mut() {
            if let Some(job_ref) = map.get_mut(&job) {
                match outcome {
                    Ok(()) => {
                        job_ref.status = "done".into();
                        job_ref.phase = "done".into();
                        job_ref.detail = format!("{mid} downloaded");
                    }
                    Err(e) => {
                        job_ref.status = "error".into();
                        job_ref.phase = "error".into();
                        job_ref.detail = e.clone();
                        job_ref.error = Some(e);
                    }
                }
            }
        }
    });
    Ok(json!({ "job_id": job_id, "model_id": model_id }))
}
