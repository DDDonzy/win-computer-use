use crate::config::MAX_INLINE_IMAGES;
use crate::error::{AppError, AppResult};
use crate::platform::overlay;
use crate::sandbox::args::ArgExtractor;
use crate::sandbox::registry::{HOST_FUNCTIONS, HostFunction, find_spec_by_name};
use crate::types::CancelToken;
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};

pub fn render_help_payload(
    name: Option<&str>,
    max_turn_ms: u64,
    max_inline_images: usize,
) -> AppResult<Value> {
    if let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) {
        let spec = find_spec_by_name(raw).ok_or_else(|| {
            AppError::invalid_arg(format!(
                "Unknown host function '{raw}'; call help() for all {} functions",
                HOST_FUNCTIONS.len()
            ))
        })?;
        let params: Vec<Value> = spec
            .params
            .iter()
            .map(|p| {
                json!({
                    "name": p.name,
                    "type": p.ty.as_str(),
                    "required": p.required,
                    "default": p.default.as_json(),
                    "description": p.description,
                })
            })
            .collect();
        return Ok(json!({
            "name": spec.name,
            "group": spec.group,
            "signature": spec.render_signature(),
            "summary": spec.summary,
            "returns": spec.returns,
            "params": params,
        }));
    }

    let mut groups = Map::new();
    let mut functions = Map::new();
    for spec in HOST_FUNCTIONS {
        let sig = spec.render_signature();
        let entry = json!({
            "name": spec.name,
            "signature": sig,
            "summary": spec.summary,
        });
        groups
            .entry(spec.group.to_string())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("group value is array")
            .push(entry);

        functions.insert(
            spec.name.to_string(),
            json!({
                "group": spec.group,
                "signature": sig,
                "summary": spec.summary,
                "returns": spec.returns,
            }),
        );
    }

    Ok(json!({
        "count": HOST_FUNCTIONS.len(),
        "max_turn_ms": max_turn_ms,
        "max_inline_images": max_inline_images,
        "usage": "Optional: call help('fn_name') for full parameter specs, defaults, and return fields.",
        "groups": Value::Object(groups),
        "functions": Value::Object(functions),
    }))
}

pub(crate) fn dispatch(
    func: HostFunction,
    mut ext: ArgExtractor<'_>,
    max_turn_ms: u64,
) -> AppResult<Value> {
    match func {
        HostFunction::SysPaths => {
            ext.finish()?;
            Ok(crate::platform::window::query_sys_paths())
        }
        HostFunction::Help => {
            let name = ext.opt_str("name")?;
            ext.finish()?;
            render_help_payload(name.as_deref(), max_turn_ms, MAX_INLINE_IMAGES)
        }
        _ => unreachable!("non-system function routed to system::dispatch"),
    }
}

pub(crate) fn sleep_bounded_checking_esc(
    dur: Duration,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_seq_at_start: u64,
) -> AppResult<()> {
    let target = Instant::now() + dur;
    loop {
        overlay::poll_esc_if_active();
        if cancel.is_esc_cancelled() || overlay::esc_trigger_seq() != esc_seq_at_start {
            return Err(AppError::emergency_stop());
        }
        if cancel.is_client_cancelled() {
            return Err(AppError::new("cancelled", "Execution cancelled by client"));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(AppError::timeout(format!(
                "Execution timed out after {timeout_ms}ms"
            )));
        }
        if now >= target {
            return Ok(());
        }
        let step_end = target.min(deadline);
        let rem = step_end.saturating_duration_since(now);
        std::thread::sleep(rem.min(Duration::from_millis(25)));
    }
}
