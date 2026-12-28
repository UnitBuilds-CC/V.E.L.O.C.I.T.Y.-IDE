use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildExecutionTarget {
    Local,
    RemoteDrone { endpoint: String },
}

/// Resolve whether compilation checks run locally or offload to a shared
/// Velocity Drone remote build pool configured via `VELOCITY_REMOTE_BUILD_URL`.
pub fn resolve_build_target() -> BuildExecutionTarget {
    resolve_build_target_from(std::env::var("VELOCITY_REMOTE_BUILD_URL").ok().as_deref())
}

pub fn resolve_build_target_from(raw: Option<&str>) -> BuildExecutionTarget {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => BuildExecutionTarget::RemoteDrone {
            endpoint: url.trim_end_matches('/').to_string(),
        },
        None => BuildExecutionTarget::Local,
    }
}

/// Memory footprint snapshot for the current process alongside its resolved
/// build target, so cloud/K8s deployments can account for coordinator vs. build-pool RAM.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessTreeMemory {
    pub working_set_bytes: u64,
    pub private_bytes: u64,
    pub target: String,
}

#[cfg(windows)]
pub fn sample_current_process_memory() -> ProcessTreeMemory {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let target = match resolve_build_target() {
        BuildExecutionTarget::Local => "local".to_string(),
        BuildExecutionTarget::RemoteDrone { endpoint } => format!("remote:{endpoint}"),
    };
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle for this process
    // and `counters` is a writable `PROCESS_MEMORY_COUNTERS_EX` of size `cb`.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            cb,
        )
    };
    if ok.is_err() {
        return ProcessTreeMemory {
            working_set_bytes: 0,
            private_bytes: 0,
            target,
        };
    }
    ProcessTreeMemory {
        working_set_bytes: counters.WorkingSetSize as u64,
        private_bytes: counters.PrivateUsage as u64,
        target,
    }
}

#[cfg(not(windows))]
pub fn sample_current_process_memory() -> ProcessTreeMemory {
    let target = match resolve_build_target() {
        BuildExecutionTarget::Local => "local".to_string(),
        BuildExecutionTarget::RemoteDrone { endpoint } => format!("remote:{endpoint}"),
    };
    ProcessTreeMemory {
        working_set_bytes: 0,
        private_bytes: 0,
        target,
    }
}

static GATE_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ATOMIC_WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Atomically write `contents` to `path` via a unique sibling temp file and
/// rename, preventing partial reads and transient sharing violations under
/// high multi-agent concurrency. Always cleans up its temp file on failure.
pub fn write_file_atomic(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.vel_tmp_{}_{}", std::process::id(), seq));

    if let Err(e) = std::fs::write(&tmp_path, contents) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let mut last_err = None;
    for attempt in 0..16u32 {
        match std::fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                );
                last_err = Some(e);
                if !retryable || attempt == 15 {
                    break;
                }
                std::thread::yield_now();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    let _ = std::fs::remove_file(&tmp_path);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationGateReport {
    pub success: bool,
    pub target: BuildExecutionTarget,
    pub modules_checked: Vec<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
    pub summary: String,
}

struct TempGateDir(PathBuf);

impl Drop for TempGateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_rustc_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with("warning:")
        && (trimmed.ends_with("warning emitted") || trimmed.ends_with("warnings emitted"))
    {
        return true;
    }
    trimmed.starts_with("error: aborting due to ")
        || trimmed.starts_with("error: could not compile ")
}

fn parse_compiler_lines(combined: &str) -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    for line in combined.lines() {
        if is_rustc_summary_line(line) {
            continue;
        }
        if line.starts_with("error[") || line.starts_with("error:") {
            errors.push(line.to_string());
        } else if line.starts_with("warning:") || line.starts_with("warning[") {
            warnings.push(line.to_string());
        }
    }
    (errors, warnings)
}

fn sanitize_mod_ident(path: &std::path::Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module");
    let mut ident = String::with_capacity(stem.len());
    for (i, ch) in stem.chars().enumerate() {
        let ok = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_'
        };
        ident.push(if ok { ch } else { '_' });
    }
    if ident.is_empty() {
        "module".to_string()
    } else {
        ident
    }
}

/// Offload an integration compile gate to a shared Velocity Drone HTTP endpoint.
/// Falls back cleanly to a structured error report on transport or JSON failure.
pub fn dispatch_remote_integration_gate(
    endpoint: &str,
    output_root: &std::path::Path,
    module_files: &[PathBuf],
) -> IntegrationGateReport {
    let start = std::time::Instant::now();
    let trimmed = endpoint.trim_end_matches('/');
    let url = format!("{trimmed}/v1/build/integration_gate");
    let modules_checked: Vec<String> = module_files
        .iter()
        .map(|p| {
            p.strip_prefix(output_root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let target = BuildExecutionTarget::RemoteDrone {
        endpoint: trimmed.to_string(),
    };
    let payload = serde_json::json!({
        "output_root": output_root.to_string_lossy().replace('\\', "/"),
        "modules": modules_checked,
    });
    let resp = ureq::post(&url)
        .timeout(Duration::from_secs(60))
        .send_json(payload);
    let duration_ms = start.elapsed().as_millis() as u64;
    match resp {
        Ok(r) => match r.into_json::<IntegrationGateReport>() {
            Ok(mut report) => {
                report.target = target;
                if report.duration_ms == 0 {
                    report.duration_ms = duration_ms;
                }
                report
            }
            Err(e) => IntegrationGateReport {
                success: false,
                target,
                modules_checked,
                errors: vec![format!("remote drone invalid JSON from {url}: {e}")],
                warnings: Vec::new(),
                duration_ms,
                summary: format!("remote integration gate JSON error: {e}"),
            },
        },
        Err(e) => IntegrationGateReport {
            success: false,
            target,
            modules_checked,
            errors: vec![format!("remote drone request failed ({url}): {e}")],
            warnings: Vec::new(),
            duration_ms,
            summary: format!("remote integration gate unreachable: {e}"),
        },
    }
}

/// Run a workspace- or crate-level integration compile gate over all generated
/// modules so cross-module type and signature drift is caught before completion.
pub fn run_workspace_integration_gate(
    output_root: &std::path::Path,
    module_files: &[PathBuf],
) -> IntegrationGateReport {
    let start = std::time::Instant::now();
    let target = resolve_build_target();
    if let BuildExecutionTarget::RemoteDrone { ref endpoint } = target {
        return dispatch_remote_integration_gate(endpoint, output_root, module_files);
    }
    let modules_checked: Vec<String> = module_files
        .iter()
        .map(|p| {
            p.strip_prefix(output_root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();

    if output_root.join("Cargo.toml").is_file() {
        let mut cmd = Command::new("cargo");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000 /* CREATE_NO_WINDOW */);
        }
        let res = cmd
            .arg("check")
            .arg("--workspace")
            .current_dir(output_root)
            .output();
        let duration_ms = start.elapsed().as_millis() as u64;
        return match res {
            Ok(output) => {
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let (errors, warnings) = parse_compiler_lines(&combined);
                let success = output.status.success() && errors.is_empty();
                let summary = if success {
                    format!(
                        "integration cargo check OK ({} warnings, {} ms)",
                        warnings.len(),
                        duration_ms
                    )
                } else {
                    format!(
                        "integration cargo check FAILED ({} errors, {} warnings, {} ms)",
                        errors.len(),
                        warnings.len(),
                        duration_ms
                    )
                };
                IntegrationGateReport {
                    success,
                    target,
                    modules_checked,
                    errors,
                    warnings,
                    duration_ms,
                    summary,
                }
            }
            Err(e) => IntegrationGateReport {
                success: false,
                target,
                modules_checked,
                errors: vec![format!("cargo check failed to run: {e}")],
                warnings: Vec::new(),
                duration_ms,
                summary: format!("integration cargo check failed to spawn: {e}"),
            },
        };
    }

    let seq = GATE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_root = std::env::temp_dir().join(format!(
        "velocity_int_gate_{}_{}_{}",
        std::process::id(),
        now_ms(),
        seq
    ));
    let _guard = TempGateDir(temp_root.clone());
    if let Err(e) = std::fs::create_dir_all(&temp_root) {
        let duration_ms = start.elapsed().as_millis() as u64;
        return IntegrationGateReport {
            success: false,
            target,
            modules_checked,
            errors: vec![format!("failed to create integration gate temp dir: {e}")],
            warnings: Vec::new(),
            duration_ms,
            summary: format!("integration gate temp dir error: {e}"),
        };
    }

    let mut lib_src = String::new();
    let mut seen_idents: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for file in module_files {
        let abs = if file.is_absolute() {
            file.clone()
        } else {
            output_root.join(file)
        };
        let normalized = abs.to_string_lossy().replace('\\', "/");
        let base_ident = sanitize_mod_ident(&abs);
        let count = seen_idents.entry(base_ident.clone()).or_insert(0);
        let ident = if *count == 0 {
            base_ident
        } else {
            format!("{base_ident}_{}", *count)
        };
        *count += 1;
        lib_src.push_str(&format!("#[path = \"{normalized}\"]\npub mod {ident};\n"));
    }

    let lib_path = temp_root.join("lib.rs");
    if let Err(e) = std::fs::write(&lib_path, &lib_src) {
        let duration_ms = start.elapsed().as_millis() as u64;
        return IntegrationGateReport {
            success: false,
            target,
            modules_checked,
            errors: vec![format!("failed to write synthetic lib.rs: {e}")],
            warnings: Vec::new(),
            duration_ms,
            summary: format!("integration gate write error: {e}"),
        };
    }

    let mut cmd = Command::new("rustc");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000 /* CREATE_NO_WINDOW */);
    }
    let res = cmd
        .arg("--crate-type")
        .arg("lib")
        .arg("--edition")
        .arg("2021")
        .arg(&lib_path)
        .arg("--out-dir")
        .arg(&temp_root)
        .output();
    let duration_ms = start.elapsed().as_millis() as u64;

    match res {
        Ok(output) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let (errors, warnings) = parse_compiler_lines(&combined);
            let success = output.status.success() && errors.is_empty();
            let summary = if success {
                format!(
                    "integration rustc OK ({} modules, {} warnings, {} ms)",
                    modules_checked.len(),
                    warnings.len(),
                    duration_ms
                )
            } else {
                format!(
                    "integration rustc FAILED ({} modules, {} errors, {} warnings, {} ms)",
                    modules_checked.len(),
                    errors.len(),
                    warnings.len(),
                    duration_ms
                )
            };
            IntegrationGateReport {
                success,
                target,
                modules_checked,
                errors,
                warnings,
                duration_ms,
                summary,
            }
        }
        Err(e) => IntegrationGateReport {
            success: false,
            target,
            modules_checked,
            errors: vec![format!("rustc failed to run: {e}")],
            warnings: Vec::new(),
            duration_ms,
            summary: format!("integration rustc failed to spawn: {e}"),
        },
    }
}

/// Default minimum byte ratio permitted when an LLM rewrites an existing file
/// (`>= 256` bytes) before the anti-gutting gate rejects the edit.
pub const DEFAULT_ANTI_GUTTING_BYTE_RATIO: f64 = 0.65;

/// Structured result of [`check_anti_gutting_gate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AntiGuttingVerdict {
    pub passed: bool,
    pub dropped_symbols: Vec<String>,
    pub introduced_stubs: usize,
    pub byte_ratio: f64,
    pub reason: Option<String>,
}

fn extract_pub_rust_symbols(source: &str) -> Vec<String> {
    let prefixes = [
        "pub async fn ",
        "pub fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "pub type ",
    ];
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        for prefix in prefixes {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !ident.is_empty() && !out.contains(&ident) {
                    out.push(ident);
                }
                break;
            }
        }
    }
    out
}

fn count_stub_macros(source: &str) -> usize {
    source.matches("todo!(").count() + source.matches("unimplemented!(").count()
}

/// Production anti-gutting & stub-rejection gate.
///
/// Rejects candidate rewrites that silently delete public Rust declarations,
/// introduce new `todo!()` / `unimplemented!()` stubs, or shrink an existing
/// file (`>= 256` bytes) below `min_byte_ratio`.
pub fn check_anti_gutting_gate(
    previous: &str,
    candidate: &str,
    min_byte_ratio: f64,
) -> AntiGuttingVerdict {
    let prev_syms = extract_pub_rust_symbols(previous);
    let cand_syms = extract_pub_rust_symbols(candidate);
    let dropped_symbols: Vec<String> = prev_syms
        .into_iter()
        .filter(|sym| !cand_syms.contains(sym))
        .collect();

    let prev_stubs = count_stub_macros(previous);
    let cand_stubs = count_stub_macros(candidate);
    let introduced_stubs = cand_stubs.saturating_sub(prev_stubs);

    let byte_ratio = if previous.is_empty() {
        1.0
    } else {
        candidate.len() as f64 / previous.len() as f64
    };

    let mut reasons = Vec::new();
    if !dropped_symbols.is_empty() {
        reasons.push(format!(
            "dropped public symbol(s): {}",
            dropped_symbols.join(", ")
        ));
    }
    if introduced_stubs > 0 {
        reasons.push(format!(
            "introduced {introduced_stubs} todo!()/unimplemented!() stub macro(s)"
        ));
    }
    if previous.len() >= 256 && byte_ratio < min_byte_ratio {
        reasons.push(format!(
            "file shrank from {}B to {}B ({:.1}% < {:.1}% floor)",
            previous.len(),
            candidate.len(),
            byte_ratio * 100.0,
            min_byte_ratio * 100.0
        ));
    }

    let passed = reasons.is_empty();
    let reason = if passed {
        None
    } else {
        Some(reasons.join("; "))
    };
    AntiGuttingVerdict {
        passed,
        dropped_symbols,
        introduced_stubs,
        byte_ratio,
        reason,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct BuildDiagnostics {
    pub timestamp_ms: u64,
    pub success: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub summary: String,
    /// The workspace holds no buildable project, so the check was not run.
    /// This is "not applicable", not a failure: consumers that count errors
    /// for badges, gates, or worker validation must treat it as neutral.
    #[serde(default)]
    pub skipped: bool,
}

pub fn diagnostics_path(workspace_root: &std::path::Path) -> PathBuf {
    workspace_root
        .join(".velocity")
        .join("build_diagnostics.json")
}

pub fn diagnostics_nda_path(workspace_root: &std::path::Path) -> PathBuf {
    workspace_root
        .join(".velocity")
        .join("build_diagnostics.nda")
}

pub fn read_latest_diagnostics(workspace_root: &std::path::Path) -> BuildDiagnostics {
    let nda_path = diagnostics_nda_path(workspace_root);
    if let Ok(raw) = std::fs::read_to_string(&nda_path) {
        if let Some(d) = parse_diagnostics_nda(&raw) {
            return d;
        }
    }
    let path = diagnostics_path(workspace_root);
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(d) = serde_json::from_slice::<BuildDiagnostics>(&bytes) {
            return d;
        }
    }
    BuildDiagnostics {
        summary: "No diagnostics available".into(),
        ..Default::default()
    }
}

static WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

pub fn spawn_build_watcher(workspace_root: PathBuf, interval_secs: u64) {
    if WATCHER_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    if let Some(parent) = diagnostics_path(&workspace_root).parent() {
        std::fs::create_dir_all(parent).ok();
    }

    thread::spawn(move || loop {
        let diag = run_cargo_check(&workspace_root);
        let _ = write_diagnostics(&workspace_root, &diag);
        thread::sleep(Duration::from_secs(interval_secs));
    });
}

/// Why [`cargo_manifest_dir`] refuses, without the path in it. Kept on one line
/// because it lands in `summary <text>` of the diagnostics NDA, where an
/// embedded newline would corrupt the record.
const NO_MANIFEST: &str = "has no Cargo.toml, and neither does any directory inside it, so there is no Rust project here to build; running cargo anyway would walk up to an enclosing repository and build that instead";

/// The directory a cargo invocation may legitimately be pointed at, or a
/// refusal explaining why there is none.
///
/// cargo finds a manifest by walking *up* out of its current directory, so
/// running it in a folder that has no `Cargo.toml` of its own does not fail --
/// it silently builds whichever ancestor project happens to contain the folder.
/// The IDE lets any directory be opened as a workspace, so pressing `Build` in
/// a scratch folder inside a Rust repo compiled the entire repo: every core,
/// for minutes, on a program nobody asked it to build -- and while that ran the
/// control bridge, which answers inside a fixed window, looked dead rather than
/// busy. Pinning the invocation to a manifest inside the workspace turns that
/// into a one-line refusal.
pub fn cargo_manifest_dir(workspace_root: &std::path::Path) -> Result<PathBuf, String> {
    if workspace_root.join("Cargo.toml").is_file() {
        return Ok(workspace_root.to_path_buf());
    }
    // A member directory opened as its own workspace: `velocity-mcp` first so
    // the common case is deterministic rather than whatever `read_dir` returns.
    let member = workspace_root.join("velocity-mcp");
    if member.join("Cargo.toml").is_file() {
        return Ok(member);
    }
    if let Ok(entries) = std::fs::read_dir(workspace_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && path.join("Cargo.toml").is_file()
            {
                return Ok(path);
            }
        }
    }
    // The workspace root arrives canonicalized, which on Windows means a
    // verbatim (`\\?\`) prefix. That prefix is load-bearing for the dispatch
    // containment checks, but this string is shown to a person in the build
    // panel and the agent loop's `Build status:` line, so it gets stripped for
    // display only.
    Err(format!(
        "{} {}",
        crate::registry::dispatch::strip_verbatim_prefix(workspace_root).display(),
        NO_MANIFEST
    ))
}

pub fn run_cargo_check(workspace_root: &std::path::Path) -> BuildDiagnostics {
    let mut diag = BuildDiagnostics {
        timestamp_ms: now_ms(),
        ..Default::default()
    };

    let cargo_dir = match cargo_manifest_dir(workspace_root) {
        Ok(dir) => dir,
        Err(reason) => {
            // No Rust project is not a broken Rust project: record the reason
            // in the summary, but emit zero errors and flag `skipped` so the
            // badge, the write gate, and orchestrator validation stay neutral.
            diag.success = false;
            diag.skipped = true;
            diag.summary = reason;
            return diag;
        }
    };

    let cmd_res = {
        let mut cmd = Command::new("cargo");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000 /* CREATE_NO_WINDOW */);
        }
        cmd.arg("check")
            .arg("--workspace")
            .current_dir(&cargo_dir)
            .env("RUSTFLAGS", "--allow=warnings")
            .output()
    };
    let output = match cmd_res {
        Ok(o) => o,
        Err(e) => {
            diag.success = false;
            diag.summary = format!("cargo check failed to run: {}", e);
            diag.errors.push(diag.summary.clone());
            return diag;
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}\n{}", stdout, stderr);

    for line in combined.lines() {
        if line.starts_with("error[") || line.starts_with("error:") {
            diag.errors.push(line.to_string());
        } else if line.starts_with("warning:") || line.starts_with("warning[") {
            diag.warnings.push(line.to_string());
        }
    }

    diag.success = output.status.success() && diag.errors.is_empty();
    diag.summary = if diag.success {
        format!("cargo check OK ({} warnings)", diag.warnings.len())
    } else {
        format!(
            "cargo check FAILED ({} errors, {} warnings)",
            diag.errors.len(),
            diag.warnings.len()
        )
    };
    diag
}

pub fn write_diagnostics(
    workspace_root: &std::path::Path,
    diag: &BuildDiagnostics,
) -> std::io::Result<()> {
    if let Some(parent) = diagnostics_nda_path(workspace_root).parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        diagnostics_nda_path(workspace_root),
        serialize_diagnostics_nda(diag),
    )?;
    std::fs::write(
        diagnostics_path(workspace_root),
        serde_json::to_string_pretty(diag)?,
    )
}

fn serialize_diagnostics_nda(diag: &BuildDiagnostics) -> String {
    let mut lines = vec![
        "build-diagnostics version 2".to_string(),
        format!("timestamp_ms {}", diag.timestamp_ms),
        format!("success {}", diag.success),
        format!("skipped {}", diag.skipped),
        format!("summary {}", encode_nda_text(&diag.summary)),
        format!("error_count {}", diag.errors.len()),
        format!("warning_count {}", diag.warnings.len()),
    ];
    for (idx, error) in diag.errors.iter().enumerate() {
        lines.push(format!("issue\terror\t{}\t{}", idx, encode_nda_text(error)));
    }
    for (idx, warning) in diag.warnings.iter().enumerate() {
        lines.push(format!(
            "issue\twarning\t{}\t{}",
            idx,
            encode_nda_text(warning)
        ));
    }
    lines.join("\n") + "\n"
}

fn parse_diagnostics_nda(raw: &str) -> Option<BuildDiagnostics> {
    let mut diag = BuildDiagnostics::default();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty()
            || line == "build-diagnostics version 1"
            || line == "build-diagnostics version 2"
        {
            continue;
        }
        if let Some(rest) = line.strip_prefix("issue\t") {
            let parts: Vec<&str> = rest.split('\t').collect();
            if parts.len() != 3 {
                return None;
            }
            let kind = parts[0];
            let _index: usize = parts[1].parse().ok()?;
            let message = decode_nda_text(parts[2]);
            match kind {
                "error" => diag.errors.push(message),
                "warning" => diag.warnings.push(message),
                _ => {}
            }
            continue;
        }
        let (key, value) = line.split_once(' ')?;
        match key {
            "timestamp_ms" => diag.timestamp_ms = value.parse().ok()?,
            "success" => diag.success = value.parse().ok()?,
            "skipped" => diag.skipped = value.parse().ok()?,
            "summary" => diag.summary = decode_nda_text(value),
            "error" => diag.errors.push(decode_nda_text(value)),
            "warning" => diag.warnings.push(decode_nda_text(value)),
            "error_count" | "warning_count" => {}
            _ => {}
        }
    }
    if diag.summary.is_empty() {
        None
    } else {
        Some(diag)
    }
}

fn encode_nda_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn decode_nda_text(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn run_self_check() {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let diag = run_cargo_check(&workspace_root);
    let _ = write_diagnostics(&workspace_root, &diag);
    if diag.success {
        println!("{}", diag.summary);
    } else {
        eprintln!("{}", diag.summary);
        for e in &diag.errors {
            eprintln!("{}", e);
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_nda_build_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let diag = BuildDiagnostics {
            timestamp_ms: 123,
            success: false,
            errors: vec!["error: failure".to_string()],
            warnings: vec!["warning: caution".to_string()],
            summary: "cargo check FAILED (1 errors, 1 warnings)".to_string(),
            skipped: false,
        };

        write_diagnostics(tmp.path(), &diag).unwrap();
        let nda = std::fs::read_to_string(diagnostics_nda_path(tmp.path())).unwrap();
        let json = std::fs::read_to_string(diagnostics_path(tmp.path())).unwrap();

        assert!(nda.starts_with("build-diagnostics version 2\n"));
        assert!(nda.contains("summary cargo check FAILED (1 errors, 1 warnings)"));
        assert!(nda.contains("error_count 1"));
        assert!(nda.contains("warning_count 1"));
        assert!(nda.contains("issue\terror\t0\terror: failure"));
        assert!(nda.contains("issue\twarning\t0\twarning: caution"));
        assert!(json.contains("\"summary\": \"cargo check FAILED (1 errors, 1 warnings)\""));
    }

    #[test]
    fn reads_nda_build_diagnostics_before_json() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".velocity")).unwrap();
        std::fs::write(
            diagnostics_nda_path(tmp.path()),
            "build-diagnostics version 2\ntimestamp_ms 7\nsuccess true\nsummary nda summary\nerror_count 1\nwarning_count 1\nissue\terror\t0\tfirst\\tproblem\nissue\twarning\t0\tnda warning\n",
        )
        .unwrap();
        std::fs::write(
            diagnostics_path(tmp.path()),
            "{\"timestamp_ms\":999,\"success\":false,\"errors\":[],\"warnings\":[],\"summary\":\"json summary\"}",
        )
        .unwrap();

        let diag = read_latest_diagnostics(tmp.path());
        assert_eq!(diag.timestamp_ms, 7);
        assert!(diag.success);
        assert_eq!(diag.summary, "nda summary");
        assert_eq!(diag.errors, vec!["first\tproblem".to_string()]);
        assert_eq!(diag.warnings, vec!["nda warning".to_string()]);
    }

    #[test]
    fn reads_legacy_v1_build_diagnostics_nda() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".velocity")).unwrap();
        std::fs::write(
            diagnostics_nda_path(tmp.path()),
            "build-diagnostics version 1\ntimestamp_ms 7\nsuccess false\nsummary legacy summary\nerror legacy error\nwarning legacy warning\n",
        )
        .unwrap();

        let diag = read_latest_diagnostics(tmp.path());
        assert_eq!(diag.timestamp_ms, 7);
        assert!(!diag.success);
        assert_eq!(diag.summary, "legacy summary");
        assert_eq!(diag.errors, vec!["legacy error".to_string()]);
        assert_eq!(diag.warnings, vec!["legacy warning".to_string()]);
    }

    #[test]
    fn encode_decode_roundtrip() {
        let original = "hello\tworld\nnew line\r\\backslash";
        let encoded = encode_nda_text(original);
        let decoded = decode_nda_text(&encoded);
        assert_eq!(decoded, original);
    }

    #[test]
    fn encode_escapes_special_chars() {
        assert_eq!(encode_nda_text("a\tb"), "a\\tb");
        assert_eq!(encode_nda_text("a\nb"), "a\\nb");
        assert_eq!(encode_nda_text("a\\b"), "a\\\\b");
    }

    #[test]
    fn decode_handles_unknown_escape() {
        // Unknown escape sequences should preserve the character
        assert_eq!(decode_nda_text("a\\xb"), "axb");
        assert_eq!(decode_nda_text("\\"), "\\"); // trailing backslash
    }

    #[test]
    fn parse_nda_empty_returns_none() {
        assert!(parse_diagnostics_nda("").is_none());
    }

    #[test]
    fn parse_nda_missing_summary_returns_none() {
        let raw = "build-diagnostics version 2\ntimestamp_ms 100\nsuccess true\n";
        assert!(parse_diagnostics_nda(raw).is_none()); // no summary
    }

    #[test]
    fn parse_nda_v2_with_issues() {
        let raw = "build-diagnostics version 2\ntimestamp_ms 50\nsuccess false\nsummary test summary\nerror_count 1\nwarning_count 1\nissue\terror\t0\tfirst error\nissue\twarning\t0\tfirst warning\n";
        let diag = parse_diagnostics_nda(raw).unwrap();
        assert_eq!(diag.timestamp_ms, 50);
        assert!(!diag.success);
        assert_eq!(diag.summary, "test summary");
        assert_eq!(diag.errors, vec!["first error".to_string()]);
        assert_eq!(diag.warnings, vec!["first warning".to_string()]);
    }

    #[test]
    fn diagnostics_paths_are_correct() {
        let root = std::path::Path::new("/tmp/test");
        assert_eq!(
            diagnostics_path(root),
            std::path::PathBuf::from("/tmp/test/.velocity/build_diagnostics.json")
        );
        assert_eq!(
            diagnostics_nda_path(root),
            std::path::PathBuf::from("/tmp/test/.velocity/build_diagnostics.nda")
        );
    }

    #[test]
    fn read_diagnostics_missing_returns_default() {
        let tmp = tempfile::tempdir().unwrap();
        let diag = read_latest_diagnostics(tmp.path());
        assert_eq!(diag.summary, "No diagnostics available");
        assert!(!diag.success);
        assert!(diag.errors.is_empty());
    }

    /// The guard against "I pressed Build and it compiled a repository I never
    /// opened". cargo walks up out of its working directory looking for a
    /// manifest, so a manifest-less scratch folder is not a failed build -- it is
    /// an unrelated project's build that takes minutes and says nothing about
    /// this workspace. Refusing is the only correct answer.
    #[test]
    fn cargo_manifest_dir_refuses_a_folder_with_no_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let err = cargo_manifest_dir(&scratch).unwrap_err();
        assert!(err.contains("no Cargo.toml"), "{err}");
        assert!(err.contains(&scratch.display().to_string()), "{err}");

        // With a manifest present it resolves to the workspace itself, and a
        // member-only layout resolves into the member -- never upward.
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(
            cargo_manifest_dir(tmp.path()).unwrap(),
            tmp.path().to_path_buf()
        );

        std::fs::remove_file(tmp.path().join("Cargo.toml")).unwrap();
        std::fs::create_dir_all(scratch.join("my-crate")).unwrap();
        std::fs::write(scratch.join("my-crate/Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(
            cargo_manifest_dir(&scratch).unwrap(),
            scratch.join("my-crate")
        );
    }

    /// The refusal sentence names the workspace, and the workspace root the agent
    /// loop hands over is canonicalized -- on Windows that means a `\\?\` prefix
    /// which a person reading `Build status:` cannot act on. The prefix stays on
    /// the real path (the dispatch containment checks depend on it) and is dropped
    /// only in the message.
    #[test]
    fn refusal_prints_a_readable_path_for_a_verbatim_root() {
        let verbatim = std::path::Path::new(r"\\?\C:\Users\dev\scratch-project");
        let err = cargo_manifest_dir(verbatim).unwrap_err();
        assert!(err.contains("no Cargo.toml"), "{err}");
        assert!(
            !err.contains(r"\\?\"),
            "{} must not carry the verbatim prefix",
            err
        );
        assert!(
            err.contains(r"C:\Users\dev\scratch-project") || !cfg!(windows),
            "{err}"
        );
    }

    /// The refusal has to survive being written into the diagnostics record,
    /// whose `summary <text>` lines are split on newlines by the reader. A
    /// multi-line explanation would corrupt the file every subsequent read parses.
    #[test]
    fn refusal_without_a_manifest_does_not_run_cargo_and_stays_one_line() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".velocity")).unwrap();

        let diag = run_cargo_check(tmp.path());
        assert!(!diag.success, "a manifest-less folder cannot be a pass");
        assert!(
            diag.skipped,
            "a manifest-less folder must be neutral, not an error"
        );
        assert!(
            diag.errors.is_empty(),
            "skip must carry zero errors: {:?}",
            diag.errors
        );
        assert!(diag.summary.contains("no Cargo.toml"), "{}", diag.summary);
        assert!(!diag.summary.contains('\n'), "multi-line: {}", diag.summary);

        write_diagnostics(tmp.path(), &diag).unwrap();
        let back = read_latest_diagnostics(tmp.path());
        assert_eq!(back.summary, diag.summary);
        assert!(!back.success);
        assert!(back.skipped, "skipped must survive the NDA round-trip");
        assert!(back.errors.is_empty());
    }

    #[test]
    fn serialize_diagnostics_nda_format() {
        let diag = BuildDiagnostics {
            timestamp_ms: 100,
            success: true,
            errors: vec![],
            warnings: vec!["warn1".to_string()],
            summary: "all good".to_string(),
            skipped: false,
        };
        let serialized = serialize_diagnostics_nda(&diag);
        assert!(serialized.starts_with("build-diagnostics version 2\n"));
        assert!(serialized.contains("timestamp_ms 100"));
        assert!(serialized.contains("success true"));
        assert!(serialized.contains("warning_count 1"));
        assert!(serialized.contains("issue\twarning\t0\twarn1"));
    }

    #[test]
    fn resolve_build_target_handles_local_and_remote_drone() {
        assert_eq!(resolve_build_target_from(None), BuildExecutionTarget::Local);
        assert_eq!(
            resolve_build_target_from(Some("   ")),
            BuildExecutionTarget::Local
        );
        assert_eq!(
            resolve_build_target_from(Some("https://drone.internal:9443/")),
            BuildExecutionTarget::RemoteDrone {
                endpoint: "https://drone.internal:9443".to_string(),
            }
        );
    }

    #[test]
    fn sample_current_process_memory_returns_nonzero_on_windows() {
        let mem = sample_current_process_memory();
        assert!(!mem.target.is_empty());
        #[cfg(windows)]
        assert!(mem.working_set_bytes > 0);
    }

    #[test]
    fn workspace_integration_gate_passes_for_compatible_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let types_rs = tmp.path().join("dom_types.rs");
        let render_rs = tmp.path().join("render_node.rs");
        std::fs::write(
            &types_rs,
            "pub struct BoxMetrics { pub width: u32, pub height: u32 }\n",
        )
        .unwrap();
        std::fs::write(
            &render_rs,
            "use crate::dom_types::BoxMetrics;\npub fn area(m: &BoxMetrics) -> u32 { m.width * m.height }\n",
        )
        .unwrap();

        let report = run_workspace_integration_gate(tmp.path(), &[types_rs, render_rs]);
        assert!(
            report.success,
            "expected pass, got errors: {:?}",
            report.errors
        );
        assert_eq!(report.modules_checked.len(), 2);
        assert!(
            report
                .modules_checked
                .iter()
                .all(|m| !m.contains(":/") && !m.starts_with('/')),
            "expected workspace-relative modules_checked, got {:?}",
            report.modules_checked
        );
        assert!(report.errors.is_empty());
    }

    #[test]
    fn workspace_integration_gate_catches_cross_module_type_error() {
        let tmp = tempfile::tempdir().unwrap();
        let types_rs = tmp.path().join("ipc_types.rs");
        let gpu_rs = tmp.path().join("gpu_client.rs");
        std::fs::write(&types_rs, "pub struct FrameId(pub u64);\n").unwrap();
        std::fs::write(
            &gpu_rs,
            "use crate::ipc_types::FrameId;\npub fn bad() -> FrameId { FrameId(\"wrong\") }\n",
        )
        .unwrap();

        let report = run_workspace_integration_gate(tmp.path(), &[types_rs, gpu_rs]);
        assert!(
            !report.success,
            "expected cross-module type mismatch failure"
        );
        assert!(!report.errors.is_empty());
    }

    #[test]
    fn dispatch_remote_integration_gate_reports_unreachable_cleanly() {
        let report = dispatch_remote_integration_gate(
            "http://127.0.0.1:1/",
            std::path::Path::new("."),
            &[PathBuf::from("src/lib.rs")],
        );
        assert!(!report.success);
        assert_eq!(
            report.target,
            BuildExecutionTarget::RemoteDrone {
                endpoint: "http://127.0.0.1:1".to_string()
            }
        );
        assert!(!report.errors.is_empty());
        assert!(report.summary.contains("unreachable"));
    }

    #[test]
    fn parse_compiler_lines_ignores_rustc_summary_lines() {
        let sample = "\
warning: unused import: `std::sync::Arc`
warning: function `main` is never used
warning: `crate_x` (lib) generated 2 warnings
warning: 2 warnings emitted
error[E0308]: mismatched types
error: aborting due to 1 previous error; 2 warnings emitted
error: could not compile `crate_x` (lib) due to 1 previous error
";
        let (errors, warnings) = parse_compiler_lines(sample);
        assert_eq!(errors.len(), 1, "errors: {errors:?}");
        assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
        assert!(warnings.iter().all(|w| !w.ends_with("warnings emitted")));
    }

    #[test]
    fn anti_gutting_gate_passes_valid_additive_edit() {
        let prev = "pub struct Header { pub id: u64 }\npub fn parse(b: &[u8]) -> Header { Header { id: b.len() as u64 } }\n";
        let cand = "pub struct Header { pub id: u64 }\npub fn parse(b: &[u8]) -> Header { Header { id: b.len() as u64 } }\npub fn valid(h: &Header) -> bool { h.id > 0 }\n";
        let v = check_anti_gutting_gate(prev, cand, DEFAULT_ANTI_GUTTING_BYTE_RATIO);
        assert!(v.passed, "expected pass, got {:?}", v.reason);
        assert!(v.dropped_symbols.is_empty());
        assert_eq!(v.introduced_stubs, 0);
    }

    #[test]
    fn anti_gutting_gate_rejects_dropped_pub_symbol_and_todo_stub() {
        let prev = "pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n";
        let cand = "pub fn alpha() -> u32 { todo!() }\n";
        let v = check_anti_gutting_gate(prev, cand, DEFAULT_ANTI_GUTTING_BYTE_RATIO);
        assert!(!v.passed);
        assert_eq!(v.dropped_symbols, vec!["beta".to_string()]);
        assert_eq!(v.introduced_stubs, 1);
    }

    #[test]
    fn anti_gutting_gate_rejects_byte_floor_shrinkage() {
        let body = "    let x = 1 + 2;\n".repeat(30);
        let prev = format!("pub fn big() -> usize {{\n{body}    0\n}}\n");
        let cand = "pub fn big() -> usize { 0 }\n";
        let v = check_anti_gutting_gate(&prev, cand, DEFAULT_ANTI_GUTTING_BYTE_RATIO);
        assert!(!v.passed);
        assert!(v.byte_ratio < DEFAULT_ANTI_GUTTING_BYTE_RATIO);
        assert!(v.reason.unwrap_or_default().contains("shrank"));
    }

    #[test]
    fn write_file_atomic_never_exposes_partial_bytes_under_16_threads() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shared.rs");
        let sentinel = "BEGIN:0000:0000:".to_string() + &"X".repeat(2048) + ":END";
        write_file_atomic(&target, sentinel.as_bytes()).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let mut handles = Vec::new();
        for tid in 0..16usize {
            let b = barrier.clone();
            let path = target.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for iter in 0..20usize {
                    let payload = format!("BEGIN:{tid:04}:{iter:04}:{}", "X".repeat(2048)) + ":END";
                    let _ = write_file_atomic(&path, payload.as_bytes());
                    if let Ok(read) = std::fs::read_to_string(&path) {
                        assert!(
                            read.starts_with("BEGIN:")
                                && read.ends_with(":END")
                                && read.len() == payload.len(),
                            "observed partial/corrupt atomic read (len={})",
                            read.len()
                        );
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".vel_tmp_"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "found leftover temp files: {leftovers:?}"
        );
    }
}
