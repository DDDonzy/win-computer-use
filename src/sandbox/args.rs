use crate::error::{AppError, AppResult};
use crate::sandbox::bridge::{SandboxCallArgs, SandboxValue};
use crate::sandbox::registry::{DefaultValue, HostFnSpec, ParamSpec, ParamType};
use crate::types::{Rect, parse_hwnd_str};
use crate::vision::GridOption;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetHandle {
    Hwnd(isize),
    ImgId(String),
}

pub struct ArgExtractor<'a> {
    spec: &'static HostFnSpec,
    pos: &'a [SandboxValue],
    kwargs: &'a [(String, SandboxValue)],
    max_pos_used: usize,
    used_kwargs: Vec<bool>,
}

impl<'a> ArgExtractor<'a> {
    pub fn new(spec: &'static HostFnSpec, args: &'a SandboxCallArgs) -> AppResult<Self> {
        let kw_len = args.kw.len();
        Ok(Self {
            spec,
            pos: args.pos.as_slice(),
            kwargs: args.kw.as_slice(),
            max_pos_used: 0,
            used_kwargs: vec![false; kw_len],
        })
    }

    fn with_sig(&self, mut err: AppError) -> AppError {
        let sig = self.spec.render_signature();
        err.message = format!("{}: {} (signature: {sig})", self.spec.name, err.message);
        err
    }

    fn lookup_spec(
        &self,
        name: &str,
        expected_ty: ParamType,
    ) -> AppResult<(usize, &'static ParamSpec)> {
        let Some((pos_idx, param)) = self.spec.param_index(name) else {
            debug_assert!(
                false,
                "Param '{name}' missing from HostFnSpec '{}'",
                self.spec.name
            );
            return Err(AppError::internal(format!(
                "Host function '{}' spec missing param '{name}'",
                self.spec.name
            )));
        };
        debug_assert_eq!(
            param.ty, expected_ty,
            "HostFnSpec '{}.{}' has type {:?}, extractor asked for {:?}",
            self.spec.name, name, param.ty, expected_ty
        );
        Ok((pos_idx, param))
    }

    fn get_arg(
        &mut self,
        name: &str,
        expected_ty: ParamType,
    ) -> AppResult<(Option<&'a SandboxValue>, &'static ParamSpec)> {
        let (pos_idx, param) = self.lookup_spec(name, expected_ty)?;
        let mut kw_match: Option<&'a SandboxValue> = None;
        for (idx, (k, v)) in self.kwargs.iter().enumerate() {
            if k == name {
                if self.used_kwargs[idx] || kw_match.is_some() {
                    return Err(AppError::invalid_arg(format!(
                        "{}(): duplicate keyword argument '{name}' (signature: {})",
                        self.spec.name,
                        self.spec.render_signature()
                    )));
                }
                self.used_kwargs[idx] = true;
                kw_match = Some(v);
            }
        }

        let pos_match = if pos_idx < self.pos.len() {
            self.max_pos_used = self.max_pos_used.max(pos_idx + 1);
            Some(&self.pos[pos_idx])
        } else {
            None
        };

        match (pos_match, kw_match) {
            (Some(_), Some(_)) => Err(AppError::invalid_arg(format!(
                "{}(): got multiple values for argument '{name}' (signature: {})",
                self.spec.name,
                self.spec.render_signature()
            ))),
            (Some(v), None) | (None, Some(v)) => Ok((Some(v), param)),
            (None, None) => Ok((None, param)),
        }
    }

    pub fn finish(self) -> AppResult<()> {
        let sig = self.spec.render_signature();
        if self.pos.len() > self.max_pos_used {
            return Err(AppError::invalid_arg(format!(
                "{}(): expected at most {} positional arguments, got {} (signature: {sig})",
                self.spec.name,
                self.max_pos_used,
                self.pos.len()
            )));
        }
        for (idx, used) in self.used_kwargs.into_iter().enumerate() {
            if !used {
                return Err(AppError::invalid_arg(format!(
                    "{}(): unexpected keyword argument '{}' (signature: {sig})",
                    self.spec.name, self.kwargs[idx].0
                )));
            }
        }
        Ok(())
    }

    fn req_raw(&mut self, name: &str, expected_ty: ParamType) -> AppResult<&'a SandboxValue> {
        let (val, param) = self.get_arg(name, expected_ty)?;
        debug_assert!(
            param.required,
            "HostFnSpec '{}.{}' is optional, handler called req_*",
            self.spec.name, name
        );
        val.ok_or_else(|| {
            AppError::invalid_arg(format!(
                "{}(): missing required argument '{name}' (signature: {})",
                self.spec.name,
                self.spec.render_signature()
            ))
        })
    }

    fn opt_non_none(
        &mut self,
        name: &str,
        expected_ty: ParamType,
    ) -> AppResult<(Option<&'a SandboxValue>, &'static ParamSpec)> {
        let (val, param) = self.get_arg(name, expected_ty)?;
        match val {
            Some(v) if v.is_none() => Ok((None, param)),
            other => Ok((other, param)),
        }
    }

    pub fn req_str(&mut self, name: &str) -> AppResult<String> {
        let v = self.req_raw(name, ParamType::Str)?;
        extract_str(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn opt_str(&mut self, name: &str) -> AppResult<Option<String>> {
        let (val, _) = self.opt_non_none(name, ParamType::Str)?;
        val.map(|v| extract_str(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    /// Accepts either a string (e.g. `"alt"` or `"ctrl+shift"`) or a list/tuple of strings
    /// (e.g. `["alt"]` or `["ctrl", "shift"]`), joining non-empty parts with `"+"`.
    pub fn opt_str_or_str_list(&mut self, name: &str) -> AppResult<Option<String>> {
        let (val, _) = self.opt_non_none(name, ParamType::Str)?;
        val.map(|v| extract_str_or_str_list(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn default_str(&mut self, name: &str) -> AppResult<String> {
        let (val, param) = self.opt_non_none(name, ParamType::Str)?;
        match val {
            Some(v) => extract_str(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::Str(s) => Ok(s.to_string()),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing Str default",
                    self.spec.name, name
                ))),
            },
        }
    }

    /// Accepts either an `img_id` string or a capture/preview dict containing `"img_id"`.
    pub fn req_img_id(&mut self, name: &str) -> AppResult<String> {
        let v = self.req_raw(name, ParamType::Str)?;
        extract_img_id(v, name).map_err(|e| self.with_sig(e))
    }

    /// Accepts either a window HWND (int, hex/dec str, window dict) or an image handle
    /// (`img_id` str or capture/preview dict containing `"img_id"`).
    /// Preview dicts (which contain both `"img_id"` and `"hwnd"`) resolve to `ImgId`
    /// so `find_text(preview, ...)` reuses the already-captured image without re-capturing.
    pub fn req_target(&mut self, name: &str) -> AppResult<TargetHandle> {
        let v = self.req_raw(name, ParamType::Target)?;
        extract_target(v, name).map_err(|e| self.with_sig(e))
    }

    /// Accepts either an optional `img_id` string or a capture/preview dict containing `"img_id"`.
    pub fn opt_img_id(&mut self, name: &str) -> AppResult<Option<String>> {
        let (val, _) = self.opt_non_none(name, ParamType::Str)?;
        val.map(|v| extract_img_id(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    /// Accepts either a `view_id` string or the preview dict returned by `img_for_ai(...)`.
    pub fn opt_view_id(&mut self, name: &str) -> AppResult<Option<String>> {
        let (val, _) = self.opt_non_none(name, ParamType::Str)?;
        match val {
            None => Ok(None),
            Some(SandboxValue::Str(s)) => Ok(Some(s.clone())),
            Some(SandboxValue::Dict(entries)) => {
                for (k, v) in entries {
                    if matches!(k, SandboxValue::Str(ks) if ks == "view_id")
                        && let SandboxValue::Str(id) = v
                    {
                        return Ok(Some(id.clone()));
                    }
                }
                Err(self.with_sig(AppError::invalid_arg(format!(
                    "Expected '{name}' to be a view_id string or preview dict containing 'view_id'"
                ))))
            }
            Some(_) => Err(self.with_sig(AppError::invalid_arg(format!(
                "Expected '{name}' to be a view_id string or preview dict"
            )))),
        }
    }

    pub fn opt_bool(&mut self, name: &str) -> AppResult<Option<bool>> {
        let (val, _) = self.opt_non_none(name, ParamType::Bool)?;
        val.map(|v| extract_bool(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn default_bool(&mut self, name: &str) -> AppResult<bool> {
        let (val, param) = self.opt_non_none(name, ParamType::Bool)?;
        match val {
            Some(v) => extract_bool(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::Bool(b) => Ok(b),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing Bool default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn req_hwnd(&mut self, name: &str) -> AppResult<isize> {
        let v = self.req_raw(name, ParamType::Hwnd)?;
        extract_hwnd(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn opt_hwnd(&mut self, name: &str) -> AppResult<Option<isize>> {
        let (val, _) = self.opt_non_none(name, ParamType::Hwnd)?;
        val.map(|v| extract_hwnd(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    /// Required positional/keyword HWND slot that explicitly accepts `None` (or `0` / `"0x0"`)
    /// when operating in `scope="screen"`.
    pub fn req_nullable_hwnd(&mut self, name: &str) -> AppResult<Option<isize>> {
        let v = self.req_raw(name, ParamType::Hwnd)?;
        if v.is_none() {
            return Ok(None);
        }
        let h = extract_hwnd(v, name).map_err(|e| self.with_sig(e))?;
        Ok(if h == 0 { None } else { Some(h) })
    }

    pub fn req_f64(&mut self, name: &str) -> AppResult<f64> {
        let v = self.req_raw(name, ParamType::F64)?;
        extract_f64(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn req_i32_rounded(&mut self, name: &str) -> AppResult<i32> {
        let v = self.req_raw(name, ParamType::I32)?;
        extract_i32_rounded(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn opt_i32_rounded(&mut self, name: &str) -> AppResult<Option<i32>> {
        let (val, _) = self.opt_non_none(name, ParamType::I32)?;
        val.map(|v| extract_i32_rounded(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn default_i32(&mut self, name: &str) -> AppResult<i32> {
        let (val, param) = self.opt_non_none(name, ParamType::I32)?;
        match val {
            Some(v) => extract_i32_rounded(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::I32(d) => Ok(d),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing I32 default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn req_u32_rounded(&mut self, name: &str) -> AppResult<u32> {
        let v = self.req_raw(name, ParamType::U32)?;
        extract_u32_rounded(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn opt_u32_rounded(&mut self, name: &str) -> AppResult<Option<u32>> {
        let (val, _) = self.opt_non_none(name, ParamType::U32)?;
        val.map(|v| extract_u32_rounded(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn default_u32(&mut self, name: &str) -> AppResult<u32> {
        let (val, param) = self.opt_non_none(name, ParamType::U32)?;
        match val {
            Some(v) => extract_u32_rounded(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::U32(d) => Ok(d),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing U32 default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn default_u64(&mut self, name: &str) -> AppResult<u64> {
        let (val, param) = self.opt_non_none(name, ParamType::U64)?;
        match val {
            Some(v) => extract_u64_rounded(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::U64(d) => Ok(d),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing U64 default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn default_u8(&mut self, name: &str) -> AppResult<u8> {
        let (val, param) = self.opt_non_none(name, ParamType::U8)?;
        match val {
            Some(v) => extract_u8_rounded(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::U8(d) => Ok(d),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing U8 default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn default_usize(&mut self, name: &str) -> AppResult<usize> {
        let (val, param) = self.opt_non_none(name, ParamType::Usize)?;
        match val {
            Some(v) => extract_usize_rounded(v, name).map_err(|e| self.with_sig(e)),
            None => match param.default {
                DefaultValue::Usize(d) => Ok(d),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing Usize default",
                    self.spec.name, name
                ))),
            },
        }
    }

    pub fn opt_rect(&mut self, name: &str) -> AppResult<Option<Rect>> {
        let (val, _) = self.opt_non_none(name, ParamType::Rect)?;
        val.map(|v| extract_rect(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn req_rgb(&mut self, name: &str) -> AppResult<[u8; 3]> {
        let v = self.req_raw(name, ParamType::Rgb)?;
        extract_rgb(v, name).map_err(|e| self.with_sig(e))
    }

    pub fn opt_rgb(&mut self, name: &str) -> AppResult<Option<[u8; 3]>> {
        let (val, _) = self.opt_non_none(name, ParamType::Rgb)?;
        val.map(|v| extract_rgb(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    pub fn opt_str_list(&mut self, name: &str) -> AppResult<Option<Vec<String>>> {
        let (val, _) = self.opt_non_none(name, ParamType::StrList)?;
        val.map(|v| extract_str_list(v, name).map_err(|e| self.with_sig(e)))
            .transpose()
    }

    /// Extracts `grid` option: `False` -> `Off`, `True` -> `Auto`, or integer step `20..=2000`.
    /// When omitted (`None`), honors the `ParamSpec` boolean default.
    pub fn default_grid(&mut self, name: &str) -> AppResult<GridOption> {
        let (val, param) = self.opt_non_none(name, ParamType::Grid)?;
        match val {
            None => match param.default {
                DefaultValue::Bool(true) => Ok(GridOption::Auto),
                DefaultValue::Bool(false) | DefaultValue::None => Ok(GridOption::Off),
                _ => Err(AppError::internal(format!(
                    "Spec '{}.{}' missing Bool default for Grid",
                    self.spec.name, name
                ))),
            },
            Some(v) => extract_grid_option(v, name).map_err(|e| self.with_sig(e)),
        }
    }
}

fn extract_str(obj: &SandboxValue, name: &str) -> AppResult<String> {
    obj.as_str().map(str::to_owned).ok_or_else(|| {
        AppError::invalid_arg(format!("'{name}' must be a str, got {}", obj.type_name()))
    })
}

fn extract_str_or_str_list(obj: &SandboxValue, name: &str) -> AppResult<String> {
    if let Some(s) = obj.as_str() {
        return Ok(s.to_owned());
    }
    if let Some(items) = obj.items() {
        let mut parts = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let s = item.as_str().ok_or_else(|| {
                AppError::invalid_arg(format!(
                    "'{name}[{idx}]' must be a str, got {}",
                    item.type_name()
                ))
            })?;
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
        return Ok(parts.join("+"));
    }
    Err(AppError::invalid_arg(format!(
        "'{name}' must be a str or list of str, got {}",
        obj.type_name()
    )))
}

fn extract_bool(obj: &SandboxValue, name: &str) -> AppResult<bool> {
    obj.as_bool().ok_or_else(|| {
        AppError::invalid_arg(format!("'{name}' must be a bool, got {}", obj.type_name()))
    })
}

fn extract_grid_option(obj: &SandboxValue, name: &str) -> AppResult<GridOption> {
    if let Some(b) = obj.as_bool() {
        return Ok(if b { GridOption::Auto } else { GridOption::Off });
    }
    if let Some(n) = obj.as_int() {
        if !(20..=2000).contains(&n) {
            return Err(AppError::invalid_arg(format!(
                "'{name}' spacing must be between 20 and 2000 pixels (or a bool), got {n}"
            )));
        }
        return Ok(GridOption::Step(n as u32));
    }
    Err(AppError::invalid_arg(format!(
        "'{name}' must be a bool or integer spacing (20..=2000), got {}",
        obj.type_name()
    )))
}

fn extract_img_id(obj: &SandboxValue, name: &str) -> AppResult<String> {
    match obj {
        SandboxValue::Str(s) => Ok(s.clone()),
        SandboxValue::Dict(entries) => {
            for (k, v) in entries {
                if matches!(k, SandboxValue::Str(ks) if ks == "img_id")
                    && let SandboxValue::Str(id) = v
                {
                    return Ok(id.clone());
                }
            }
            Err(AppError::invalid_arg(format!(
                "'{name}' dict missing string 'img_id' field"
            )))
        }
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an img_id str or capture dict, got {}",
            obj.type_name()
        ))),
    }
}

fn extract_target(obj: &SandboxValue, name: &str) -> AppResult<TargetHandle> {
    match obj {
        SandboxValue::Int(_) | SandboxValue::BigInt(_) => {
            Ok(TargetHandle::Hwnd(extract_hwnd(obj, name)?))
        }
        SandboxValue::Str(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with("0x")
                || trimmed.starts_with("0X")
                || trimmed.parse::<isize>().is_ok()
            {
                Ok(TargetHandle::Hwnd(parse_hwnd_str(trimmed)?))
            } else if !trimmed.is_empty() {
                Ok(TargetHandle::ImgId(trimmed.to_string()))
            } else {
                Err(AppError::invalid_arg(format!("'{name}' cannot be empty")))
            }
        }
        SandboxValue::Dict(entries) => {
            for (k, v) in entries {
                if matches!(k, SandboxValue::Str(ks) if ks == "img_id")
                    && let SandboxValue::Str(id) = v
                {
                    return Ok(TargetHandle::ImgId(id.clone()));
                }
            }
            for (k, v) in entries {
                if matches!(k, SandboxValue::Str(ks) if ks == "hwnd") {
                    return Ok(TargetHandle::Hwnd(extract_hwnd(v, name)?));
                }
            }
            Err(AppError::invalid_arg(format!(
                "'{name}' dict missing 'img_id' or 'hwnd' field"
            )))
        }
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an HWND, img_id str, or window/capture/preview dict, got {}",
            obj.type_name()
        ))),
    }
}

fn extract_hwnd(obj: &SandboxValue, name: &str) -> AppResult<isize> {
    match obj {
        SandboxValue::Int(i) => Ok(*i as isize),
        SandboxValue::BigInt(s) => {
            if let Ok(u) = s.parse::<u64>() {
                Ok(u as usize as isize)
            } else {
                Err(AppError::invalid_arg(format!(
                    "'{name}' integer HWND out of 64-bit range"
                )))
            }
        }
        SandboxValue::Str(s) => parse_hwnd_str(s),
        SandboxValue::Dict(entries) => {
            for (k, v) in entries {
                if matches!(k, SandboxValue::Str(ks) if ks == "hwnd") {
                    return extract_hwnd(v, name);
                }
            }
            Err(AppError::invalid_arg(format!(
                "'{name}' dict missing 'hwnd' field"
            )))
        }
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an int, hex/dec str, or dict containing 'hwnd', got {}",
            obj.type_name()
        ))),
    }
}

fn extract_f64(obj: &SandboxValue, name: &str) -> AppResult<f64> {
    let f = obj.as_float().ok_or_else(|| {
        AppError::invalid_arg(format!(
            "'{name}' must be an int or float, got {}",
            obj.type_name()
        ))
    })?;
    if !f.is_finite() {
        return Err(AppError::invalid_arg(format!("'{name}' must be finite")));
    }
    Ok(f)
}

pub(crate) fn round_f64_to_i32(f: f64, name: &str) -> AppResult<i32> {
    if !f.is_finite() {
        return Err(AppError::invalid_arg(format!("'{name}' must be finite")));
    }
    let r = f.round();
    if r < i32::MIN as f64 || r > i32::MAX as f64 {
        return Err(AppError::invalid_arg(format!(
            "'{name}' ({r}) out of i32 range"
        )));
    }
    Ok(r as i32)
}

fn extract_i32_rounded(obj: &SandboxValue, name: &str) -> AppResult<i32> {
    match obj {
        SandboxValue::Int(i) => i32::try_from(*i)
            .map_err(|_| AppError::invalid_arg(format!("'{name}' ({i}) out of i32 range"))),
        SandboxValue::BigInt(_) => Err(AppError::invalid_arg(format!("'{name}' out of i32 range"))),
        SandboxValue::Float(f) => round_f64_to_i32(*f, name),
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an int or float, got {}",
            obj.type_name()
        ))),
    }
}

fn extract_u32_rounded(obj: &SandboxValue, name: &str) -> AppResult<u32> {
    match obj {
        SandboxValue::Int(i) => u32::try_from(*i)
            .map_err(|_| AppError::invalid_arg(format!("'{name}' ({i}) must be in 0..=u32::MAX"))),
        SandboxValue::BigInt(_) => Err(AppError::invalid_arg(format!("'{name}' out of u32 range"))),
        SandboxValue::Float(f) => {
            if !f.is_finite() {
                return Err(AppError::invalid_arg(format!("'{name}' must be finite")));
            }
            let r = f.round();
            if r < 0.0 || r > u32::MAX as f64 {
                return Err(AppError::invalid_arg(format!(
                    "'{name}' ({r}) must be non-negative and fit in u32"
                )));
            }
            Ok(r as u32)
        }
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an int or float, got {}",
            obj.type_name()
        ))),
    }
}

fn extract_u64_rounded(obj: &SandboxValue, name: &str) -> AppResult<u64> {
    match obj {
        SandboxValue::Int(i) => u64::try_from(*i)
            .map_err(|_| AppError::invalid_arg(format!("'{name}' ({i}) must be non-negative"))),
        SandboxValue::BigInt(s) => s
            .parse::<u64>()
            .map_err(|_| AppError::invalid_arg(format!("'{name}' out of u64 range"))),
        SandboxValue::Float(f) => {
            if !f.is_finite() {
                return Err(AppError::invalid_arg(format!("'{name}' must be finite")));
            }
            let r = f.round();
            if r < 0.0 || r > u64::MAX as f64 {
                return Err(AppError::invalid_arg(format!(
                    "'{name}' ({r}) must be non-negative"
                )));
            }
            Ok(r as u64)
        }
        _ => Err(AppError::invalid_arg(format!(
            "'{name}' must be an int or float, got {}",
            obj.type_name()
        ))),
    }
}

fn extract_usize_rounded(obj: &SandboxValue, name: &str) -> AppResult<usize> {
    let val = extract_u64_rounded(obj, name)?;
    usize::try_from(val)
        .map_err(|_| AppError::invalid_arg(format!("'{name}' ({val}) out of usize range")))
}

fn extract_u8_rounded(obj: &SandboxValue, name: &str) -> AppResult<u8> {
    let val = extract_i32_rounded(obj, name)?;
    u8::try_from(val)
        .map_err(|_| AppError::invalid_arg(format!("'{name}' ({val}) must be in 0..=255")))
}

fn extract_rect(obj: &SandboxValue, name: &str) -> AppResult<Rect> {
    if let Some(items) = obj.items() {
        if items.len() != 4 {
            return Err(AppError::invalid_arg(format!(
                "'{name}' must have 4 elements [x, y, w, h], got {}",
                items.len()
            )));
        }
        let x = extract_i32_rounded(&items[0], "region[0] (x)")?;
        let y = extract_i32_rounded(&items[1], "region[1] (y)")?;
        let w = extract_u32_rounded(&items[2], "region[2] (w)")?;
        let h = extract_u32_rounded(&items[3], "region[3] (h)")?;
        return Ok(Rect::new(x, y, w, h));
    }
    if let Some(pairs) = obj.pairs() {
        let mut x = None;
        let mut y = None;
        let mut w = None;
        let mut h = None;
        for (k, v) in pairs {
            match k.as_str() {
                Some("x") => x = Some(extract_i32_rounded(v, "region.x")?),
                Some("y") => y = Some(extract_i32_rounded(v, "region.y")?),
                Some("w") | Some("width") => w = Some(extract_u32_rounded(v, "region.w")?),
                Some("h") | Some("height") => h = Some(extract_u32_rounded(v, "region.h")?),
                _ => {}
            }
        }
        if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
            return Ok(Rect::new(x, y, w, h));
        }
    }
    Err(AppError::invalid_arg(format!(
        "'{name}' must be [x, y, w, h] or {{x, y, w, h}}, got {}",
        obj.type_name()
    )))
}

fn extract_rgb(obj: &SandboxValue, name: &str) -> AppResult<[u8; 3]> {
    if let Some(s) = obj.as_str() {
        let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
        if hex.len() == 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return Ok([r, g, b]);
        }
        if hex.len() == 3
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..1], 16),
                u8::from_str_radix(&hex[1..2], 16),
                u8::from_str_radix(&hex[2..3], 16),
            )
        {
            return Ok([r * 17, g * 17, b * 17]);
        }
        return Err(AppError::invalid_arg(format!(
            "'{name}' hex string must be '#RRGGBB' or '#RGB', got '{s}'"
        )));
    }
    let items = obj.items().ok_or_else(|| {
        AppError::invalid_arg(format!(
            "'{name}' must be [r, g, b] or '#RRGGBB', got {}",
            obj.type_name()
        ))
    })?;
    if items.len() != 3 {
        return Err(AppError::invalid_arg(format!(
            "'{name}' must have 3 elements [r, g, b], got {}",
            items.len()
        )));
    }
    let r = extract_u8_rounded(&items[0], "rgb[0]")?;
    let g = extract_u8_rounded(&items[1], "rgb[1]")?;
    let b = extract_u8_rounded(&items[2], "rgb[2]")?;
    Ok([r, g, b])
}

fn extract_str_list(obj: &SandboxValue, name: &str) -> AppResult<Vec<String>> {
    let items = obj.items().ok_or_else(|| {
        AppError::invalid_arg(format!(
            "'{name}' must be a list/tuple of strings, got {}",
            obj.type_name()
        ))
    })?;
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let s = item.as_str().ok_or_else(|| {
            AppError::invalid_arg(format!(
                "'{name}[{idx}]' must be a str, got {}",
                item.type_name()
            ))
        })?;
        out.push(s.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::registry::{HostFunction, ParamSpec};

    #[test]
    fn custom_spec_order_and_default_drive_extractor_and_error_signature() {
        static TEST_SPEC: HostFnSpec = HostFnSpec {
            func: HostFunction::ImgForAi,
            name: "pilot_fn",
            group: "capture",
            summary: "Pilot spec test",
            params: &[
                ParamSpec {
                    name: "second_first",
                    ty: ParamType::Str,
                    required: true,
                    default: DefaultValue::None,
                    description: "Reordered required param",
                },
                ParamSpec {
                    name: "max_dim",
                    ty: ParamType::U32,
                    required: false,
                    default: DefaultValue::U32(640),
                    description: "Custom default 640",
                },
            ],
            returns: "dict",
        };

        let call_args = SandboxCallArgs::from_pos(vec![SandboxValue::string("hello")]);
        let mut ext = ArgExtractor::new(&TEST_SPEC, &call_args).unwrap();
        let s = ext.req_str("second_first").unwrap();
        let max_dim = ext.default_u32("max_dim").unwrap();
        ext.finish().unwrap();
        assert_eq!((s, max_dim), ("hello".to_string(), 640));

        // Unknown kwarg error includes spec.render_signature()
        let bad_args = SandboxCallArgs::from_pos_kw(
            Vec::new(),
            vec![("bogus".to_string(), SandboxValue::int(1))],
        );
        let ext_bad = ArgExtractor::new(&TEST_SPEC, &bad_args).unwrap();
        let err = ext_bad.finish().unwrap_err();
        assert!(err.message.contains("pilot_fn(second_first, max_dim=640)"));
    }

    #[test]
    fn opt_str_or_str_list_accepts_str_and_list() {
        let spec = crate::sandbox::registry::find_spec(HostFunction::WinDrag);

        let args_str = SandboxCallArgs::from_pos_kw(
            Vec::new(),
            vec![("modifiers".to_string(), SandboxValue::string("ctrl+alt"))],
        );
        let mut ext = ArgExtractor::new(spec, &args_str).unwrap();
        assert_eq!(
            ext.opt_str_or_str_list("modifiers").unwrap().as_deref(),
            Some("ctrl+alt")
        );

        let args_list = SandboxCallArgs::from_pos_kw(
            Vec::new(),
            vec![(
                "modifiers".to_string(),
                SandboxValue::List(vec![
                    SandboxValue::string("ctrl"),
                    SandboxValue::string("shift"),
                ]),
            )],
        );
        let mut ext = ArgExtractor::new(spec, &args_list).unwrap();
        assert_eq!(
            ext.opt_str_or_str_list("modifiers").unwrap().as_deref(),
            Some("ctrl+shift")
        );

        let args_empty = SandboxCallArgs::from_pos_kw(
            Vec::new(),
            vec![("modifiers".to_string(), SandboxValue::List(Vec::new()))],
        );
        let mut ext = ArgExtractor::new(spec, &args_empty).unwrap();
        assert_eq!(
            ext.opt_str_or_str_list("modifiers").unwrap().as_deref(),
            Some("")
        );

        let args_bad = SandboxCallArgs::from_pos_kw(
            Vec::new(),
            vec![(
                "modifiers".to_string(),
                SandboxValue::List(vec![SandboxValue::int(1)]),
            )],
        );
        let mut ext = ArgExtractor::new(spec, &args_bad).unwrap();
        assert!(ext.opt_str_or_str_list("modifiers").is_err());
    }
}
