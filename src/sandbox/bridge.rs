use crate::error::{AppError, AppResult};
use crate::types::ExecError;
use rustpython_vm::builtins::{
    PyBaseException, PyByteArray, PyBytes, PyDictRef, PyFloat, PyFrozenSet, PyInt, PyList, PySet,
    PyStr, PyTuple,
};
use rustpython_vm::{AsObject, Py, PyObject, PyObjectRef, VirtualMachine};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

pub(crate) const MAX_JSON_DEPTH: usize = 64;
pub(crate) const MAX_STDOUT_BYTES: usize = 6 * 1024;
pub(crate) const STDOUT_TRUNCATED_SUFFIX: &str =
    "\n...[stdout truncated at 6KB; filter/summarize in Python]";

/// Engine-agnostic value carrier for arguments passed from Python into host bindings.
#[derive(Debug, Clone, PartialEq)]
pub enum SandboxValue {
    None,
    Bool(bool),
    Int(i64),
    BigInt(String),
    Float(f64),
    Str(String),
    List(Vec<SandboxValue>),
    Dict(Vec<(SandboxValue, SandboxValue)>),
    Other { type_name: String, repr: String },
}

impl SandboxValue {
    pub fn none() -> Self {
        Self::None
    }

    pub fn bool(b: bool) -> Self {
        Self::Bool(b)
    }

    pub fn int(i: i64) -> Self {
        Self::Int(i)
    }

    pub fn float(f: f64) -> Self {
        Self::Float(f)
    }

    pub fn string(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    pub fn list(items: impl Into<Vec<SandboxValue>>) -> Self {
        Self::List(items.into())
    }

    pub fn dict(pairs: impl Into<Vec<(SandboxValue, SandboxValue)>>) -> Self {
        Self::Dict(pairs.into())
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn type_name(&self) -> &str {
        match self {
            Self::None => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::BigInt(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::List(_) => "list",
            Self::Dict(_) => "dict",
            Self::Other { type_name, .. } => type_name.as_str(),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::Int(i) => Some(*i as f64),
            Self::BigInt(s) => s.parse::<f64>().ok(),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<&[SandboxValue]> {
        match self {
            Self::List(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    pub fn pairs(&self) -> Option<&[(SandboxValue, SandboxValue)]> {
        match self {
            Self::Dict(pairs) => Some(pairs.as_slice()),
            _ => None,
        }
    }
}

/// Engine-agnostic positional + keyword call arguments passed to [`crate::sandbox::args::ArgExtractor`].
#[derive(Debug, Clone, Default)]
pub struct SandboxCallArgs {
    pub pos: Vec<SandboxValue>,
    pub kw: Vec<(String, SandboxValue)>,
}

impl SandboxCallArgs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_pos(pos: Vec<SandboxValue>) -> Self {
        Self {
            pos,
            kw: Vec::new(),
        }
    }

    pub fn from_pos_kw(pos: Vec<SandboxValue>, kw: Vec<(String, SandboxValue)>) -> Self {
        Self { pos, kw }
    }
}

#[derive(Debug, Default)]
struct BoundedStdoutState {
    buf: String,
    truncated: bool,
}

/// Thread-safe bounded stdout buffer shared between the RustPython VM stream and `SandboxSession`.
#[derive(Debug, Clone)]
pub(crate) struct SharedStdoutBuffer {
    inner: Arc<Mutex<BoundedStdoutState>>,
    max_bytes: usize,
}

impl SharedStdoutBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BoundedStdoutState::default())),
            max_bytes,
        }
    }

    pub(crate) fn reset(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.buf.clear();
            guard.truncated = false;
        }
    }

    pub(crate) fn append_str(&self, text: &str) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.truncated {
            return;
        }
        let rem = self.max_bytes.saturating_sub(guard.buf.len());
        if text.len() <= rem {
            guard.buf.push_str(text);
        } else {
            let mut end = rem;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            guard.buf.push_str(&text[..end]);
            guard.buf.push_str(STDOUT_TRUNCATED_SUFFIX);
            guard.truncated = true;
        }
    }

    pub(crate) fn take_string(&self) -> String {
        match self.inner.lock() {
            Ok(mut guard) => {
                guard.truncated = false;
                std::mem::take(&mut guard.buf)
            }
            Err(_) => String::new(),
        }
    }
}

pub(crate) fn serialize_to_json<T: Serialize>(value: &T) -> AppResult<Value> {
    serde_json::to_value(value).map_err(Into::into)
}

pub(crate) fn json_to_py(vm: &VirtualMachine, val: &Value) -> AppResult<PyObjectRef> {
    json_to_py_depth(vm, val, 0)
}

fn json_to_py_depth(vm: &VirtualMachine, val: &Value, depth: usize) -> AppResult<PyObjectRef> {
    if depth > MAX_JSON_DEPTH {
        return Err(AppError::internal("JSON nesting depth exceeded"));
    }
    match val {
        Value::Null => Ok(vm.ctx.none()),
        Value::Bool(b) => Ok(vm.ctx.new_bool(*b).into()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(vm.ctx.new_int(i).into())
            } else if let Some(u) = n.as_u64() {
                Ok(vm.ctx.new_int(u).into())
            } else if let Some(f) = n.as_f64() {
                Ok(vm.ctx.new_float(f).into())
            } else {
                Ok(vm.ctx.new_str(n.to_string()).into())
            }
        }
        Value::String(s) => Ok(vm.ctx.new_str(s.as_str()).into()),
        Value::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                items.push(json_to_py_depth(vm, item, depth + 1)?);
            }
            Ok(vm.ctx.new_list(items).into())
        }
        Value::Object(map) => {
            let dict = vm.ctx.new_dict();
            for (k, v) in map {
                let py_val = json_to_py_depth(vm, v, depth + 1)?;
                dict.set_item(k.as_str(), py_val, vm).map_err(|_| {
                    AppError::internal(format!("Failed to insert dict key '{k}' into Python dict"))
                })?;
            }
            Ok(dict.into())
        }
    }
}

fn py_repr_string(vm: &VirtualMachine, obj: &PyObject) -> String {
    obj.repr(vm)
        .map(|s| s.as_wtf8().to_string_lossy().into_owned())
        .unwrap_or_else(|_| format!("<{}>", obj.class().name()))
}

fn py_str_lossy(vm: &VirtualMachine, obj: &PyObject) -> String {
    if let Some(s) = obj.downcast_ref::<PyStr>() {
        return s.as_wtf8().to_string_lossy().into_owned();
    }
    obj.str(vm)
        .map(|s| s.as_wtf8().to_string_lossy().into_owned())
        .unwrap_or_else(|_| py_repr_string(vm, obj))
}

pub(crate) fn py_to_sandbox_value(vm: &VirtualMachine, obj: &PyObject) -> SandboxValue {
    let mut seen = HashSet::new();
    py_to_sandbox_value_depth(vm, obj, 0, &mut seen)
}

fn py_to_sandbox_value_depth(
    vm: &VirtualMachine,
    obj: &PyObject,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> SandboxValue {
    if depth > MAX_JSON_DEPTH {
        return SandboxValue::Other {
            type_name: obj.class().name().to_string(),
            repr: py_repr_string(vm, obj),
        };
    }
    if vm.is_none(obj) {
        return SandboxValue::None;
    }
    if obj.fast_isinstance(vm.ctx.types.bool_type) {
        return SandboxValue::Bool(obj.try_to_bool(vm).unwrap_or(false));
    }
    if let Some(py_i) = obj.downcast_ref::<PyInt>() {
        let bi = py_i.as_bigint();
        if let Ok(i) = i64::try_from(bi) {
            return SandboxValue::Int(i);
        }
        return SandboxValue::BigInt(bi.to_string());
    }
    if let Some(py_f) = obj.downcast_ref::<PyFloat>() {
        return SandboxValue::Float(py_f.to_f64());
    }
    if let Some(s) = obj.downcast_ref::<PyStr>() {
        return SandboxValue::Str(s.as_wtf8().to_string_lossy().into_owned());
    }
    if let Some(list) = obj.downcast_ref::<PyList>() {
        let id = obj.get_id();
        if !seen.insert(id) {
            return SandboxValue::Other {
                type_name: "list".to_string(),
                repr: "[...]".to_string(),
            };
        }
        let borrowed: Vec<PyObjectRef> = list.borrow_vec().to_vec();
        let out = borrowed
            .iter()
            .map(|item| py_to_sandbox_value_depth(vm, item, depth + 1, seen))
            .collect();
        seen.remove(&id);
        return SandboxValue::List(out);
    }
    if let Some(tuple) = obj.downcast_ref::<PyTuple>() {
        let out = tuple
            .as_slice()
            .iter()
            .map(|item| py_to_sandbox_value_depth(vm, item, depth + 1, seen))
            .collect();
        return SandboxValue::List(out);
    }
    if obj.fast_isinstance(vm.ctx.types.dict_type)
        && let Ok(dict) = obj.to_owned().downcast::<rustpython_vm::builtins::PyDict>()
    {
        let id = obj.get_id();
        if !seen.insert(id) {
            return SandboxValue::Other {
                type_name: "dict".to_string(),
                repr: "{...}".to_string(),
            };
        }
        let pairs: Vec<(PyObjectRef, PyObjectRef)> = dict.into_iter().collect();
        let out = pairs
            .iter()
            .map(|(k, v)| {
                (
                    py_to_sandbox_value_depth(vm, k, depth + 1, seen),
                    py_to_sandbox_value_depth(vm, v, depth + 1, seen),
                )
            })
            .collect();
        seen.remove(&id);
        return SandboxValue::Dict(out);
    }
    SandboxValue::Other {
        type_name: obj.class().name().to_string(),
        repr: py_repr_string(vm, obj),
    }
}

/// Recursive cycle-safe converter from a RustPython `PyObject` to `serde_json::Value`.
pub(crate) fn py_to_json(vm: &VirtualMachine, obj: &PyObject) -> Value {
    let mut seen = HashSet::new();
    py_to_json_depth(vm, obj, 0, &mut seen)
}

fn py_to_json_depth(
    vm: &VirtualMachine,
    obj: &PyObject,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> Value {
    if depth > MAX_JSON_DEPTH {
        return Value::String(py_repr_string(vm, obj));
    }
    if vm.is_none(obj) {
        return Value::Null;
    }
    if obj.fast_isinstance(vm.ctx.types.bool_type) {
        return Value::Bool(obj.try_to_bool(vm).unwrap_or(false));
    }
    if let Some(py_i) = obj.downcast_ref::<PyInt>() {
        let bi = py_i.as_bigint();
        if let Ok(i) = i64::try_from(bi) {
            return Value::Number(i.into());
        }
        if let Ok(u) = u64::try_from(bi) {
            return Value::Number(u.into());
        }
        return Value::String(bi.to_string());
    }
    if let Some(py_f) = obj.downcast_ref::<PyFloat>() {
        let f = py_f.to_f64();
        return serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(py_repr_string(vm, obj)));
    }
    if let Some(s) = obj.downcast_ref::<PyStr>() {
        return Value::String(s.as_wtf8().to_string_lossy().into_owned());
    }
    if let Some(bytes) = obj.downcast_ref::<PyBytes>() {
        return Value::Array(
            bytes
                .as_bytes()
                .iter()
                .map(|&b| Value::Number(b.into()))
                .collect(),
        );
    }
    if let Some(ba) = obj.downcast_ref::<PyByteArray>() {
        let borrowed = ba.borrow_buf();
        return Value::Array(borrowed.iter().map(|&b| Value::Number(b.into())).collect());
    }
    if let Some(list) = obj.downcast_ref::<PyList>() {
        let id = obj.get_id();
        if !seen.insert(id) {
            return Value::String("[...]".to_string());
        }
        let items: Vec<PyObjectRef> = list.borrow_vec().to_vec();
        let arr = items
            .iter()
            .map(|item| py_to_json_depth(vm, item, depth + 1, seen))
            .collect();
        seen.remove(&id);
        return Value::Array(arr);
    }
    if let Some(tuple) = obj.downcast_ref::<PyTuple>() {
        let arr = tuple
            .as_slice()
            .iter()
            .map(|item| py_to_json_depth(vm, item, depth + 1, seen))
            .collect();
        return Value::Array(arr);
    }
    if let Some(set) = obj.downcast_ref::<PySet>() {
        let arr = set
            .elements()
            .iter()
            .map(|item| py_to_json_depth(vm, item, depth + 1, seen))
            .collect();
        return Value::Array(arr);
    }
    if let Some(fset) = obj.downcast_ref::<PyFrozenSet>() {
        let arr = fset
            .elements()
            .iter()
            .map(|item| py_to_json_depth(vm, item, depth + 1, seen))
            .collect();
        return Value::Array(arr);
    }
    if obj.fast_isinstance(vm.ctx.types.dict_type)
        && let Ok(dict) = obj.to_owned().downcast::<rustpython_vm::builtins::PyDict>()
    {
        return py_dict_to_json(vm, dict, depth, seen);
    }
    Value::String(py_repr_string(vm, obj))
}

fn py_dict_to_json(
    vm: &VirtualMachine,
    dict: PyDictRef,
    depth: usize,
    seen: &mut HashSet<usize>,
) -> Value {
    let id = dict.as_object().get_id();
    if !seen.insert(id) {
        return Value::String("{...}".to_string());
    }
    let pairs: Vec<(PyObjectRef, PyObjectRef)> = dict.into_iter().collect();
    let mut map = Map::with_capacity(pairs.len());
    for (k, v) in &pairs {
        let key_str = py_str_lossy(vm, k);
        map.insert(key_str, py_to_json_depth(vm, v, depth + 1, seen));
    }
    seen.remove(&id);
    Value::Object(map)
}

pub(crate) fn exec_error_from_py(vm: &VirtualMachine, exc: &Py<PyBaseException>) -> ExecError {
    let exc_class = exc.class();
    let type_name = exc_class.name().to_string();

    let raw_msg = exc
        .as_object()
        .str(vm)
        .map(|s| s.as_wtf8().to_string_lossy().into_owned())
        .unwrap_or_default();
    let msg = if raw_msg.is_empty() {
        type_name.clone()
    } else {
        raw_msg
    };

    let kind = if exc_class.fast_issubclass(vm.ctx.exceptions.timeout_error)
        || msg.contains("time limit exceeded")
    {
        "timeout".to_string()
    } else if msg.contains("emergency stop") {
        "emergency_stop".to_string()
    } else {
        type_name
    };

    let mut tb = String::new();
    let _ = vm.write_exception(&mut tb, exc);
    let traceback = if tb.trim().is_empty() {
        None
    } else {
        Some(tb.trim_end().to_string())
    };

    ExecError {
        kind,
        message: msg,
        hint: None,
        traceback,
    }
}

pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpython_vm::Interpreter;
    use serde_json::json;

    #[test]
    fn py_to_json_and_json_to_py_roundtrip_nested_structures() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                Interpreter::without_stdlib(Default::default()).enter(|vm| {
                    let input = json!({
                        "n": 42,
                        "f": 3.5,
                        "b": true,
                        "none": null,
                        "arr": ["hello", [1, 2]]
                    });
                    let py_obj = json_to_py(vm, &input).unwrap();
                    let roundtripped = py_to_json(vm, &py_obj);
                    assert_eq!(roundtripped, input);
                });
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
