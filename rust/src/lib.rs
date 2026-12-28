//! C FFI bindings for Lightning CSS.
//!
//! # Safety
//!
//! Every function here requires that pointer arguments are valid, NUL-terminated C strings unless
//! documented as nullable. Returned pointers are owned by the caller and must be released with
//! `lightningcss_string_free` or `lightningcss_result_free`.

#![allow(clippy::missing_safety_doc)]

mod options;
mod scope;

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{Arc, RwLock};

use lightningcss::bundler::{BundleErrorKind, Bundler, FileProvider};
use lightningcss::stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleAttribute, StyleSheet};
use lightningcss::visitor::Visit;
use parcel_sourcemap::SourceMap;

use crate::options::{Diagnostic, ParseResult, TransformOptions, TransformResult};
use crate::scope::Scoper;

pub const VERSION: &str = env!("GEM_VERSION");
pub const LIGHTNINGCSS_VERSION: &str = env!("LIGHTNINGCSS_VERSION");

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightningCssErrorCode {
  None = 0,
  Parse,
  Option,
  Bundle,
  Internal,
  Panic,
}

#[repr(C)]
pub struct LightningCssResult {
  pub value: *mut c_char,
  pub error: *mut c_char,
  pub code: LightningCssErrorCode,
}

impl LightningCssResult {
  fn ok(value: String) -> Self {
    Self {
      value: into_c_string(value),
      error: ptr::null_mut(),
      code: LightningCssErrorCode::None,
    }
  }

  fn err(failure: Failure) -> Self {
    Self {
      value: ptr::null_mut(),
      error: into_c_string(serde_json::to_string(&failure.diagnostic).unwrap_or(failure.diagnostic.message)),
      code: failure.code,
    }
  }
}

pub struct Failure {
  code: LightningCssErrorCode,
  diagnostic: Diagnostic,
}

impl Failure {
  fn parse(diagnostic: impl Into<Diagnostic>) -> Self {
    Self {
      code: LightningCssErrorCode::Parse,
      diagnostic: diagnostic.into(),
    }
  }

  fn option(diagnostic: impl Into<Diagnostic>) -> Self {
    Self {
      code: LightningCssErrorCode::Option,
      diagnostic: diagnostic.into(),
    }
  }

  fn bundle(diagnostic: impl Into<Diagnostic>) -> Self {
    Self {
      code: LightningCssErrorCode::Bundle,
      diagnostic: diagnostic.into(),
    }
  }

  fn panic(diagnostic: impl Into<Diagnostic>) -> Self {
    Self {
      code: LightningCssErrorCode::Panic,
      diagnostic: diagnostic.into(),
    }
  }

  fn internal(diagnostic: impl Into<Diagnostic>) -> Self {
    Self {
      code: LightningCssErrorCode::Internal,
      diagnostic: diagnostic.into(),
    }
  }
}

fn into_c_string(value: impl Into<Vec<u8>>) -> *mut c_char {
  CString::new(value).unwrap_or_default().into_raw()
}

unsafe fn borrow_str<'a>(pointer: *const c_char, label: &str) -> Result<&'a str, Failure> {
  if pointer.is_null() {
    return Err(Failure::internal(format!("{label} is null")));
  }

  CStr::from_ptr(pointer)
    .to_str()
    .map_err(|error| Failure::internal(format!("Invalid UTF-8 in {label}: {error}")))
}

unsafe fn borrow_options(pointer: *const c_char) -> Result<TransformOptions, Failure> {
  if pointer.is_null() {
    return Ok(TransformOptions::default());
  }

  let json = borrow_str(pointer, "options")?;

  if json.trim().is_empty() {
    return Ok(TransformOptions::default());
  }

  serde_json::from_str(json).map_err(|error| Failure::option(format!("Invalid options: {error}")))
}

fn parse_source<'i>(code: &'i str, options: &TransformOptions) -> Result<ParseResult<StyleSheet<'i>>, Failure> {
  let collected = Arc::new(RwLock::new(Vec::new()));

  let parser_options = ParserOptions {
    filename: options.filename.clone().unwrap_or_default(),
    error_recovery: options.error_recovery,
    warnings: Some(collected.clone()),
    ..ParserOptions::default()
  };

  let stylesheet =
    StyleSheet::parse(code, parser_options).map_err(|error| Failure::parse(Diagnostic::from_error(&error)))?;

  let warnings = collected
    .read()
    .map(|warnings| warnings.iter().map(Diagnostic::from_error).collect())
    .unwrap_or_default();

  Ok(ParseResult { stylesheet, warnings })
}

fn read_input_source_map(options: &TransformOptions) -> Result<Option<SourceMap>, Failure> {
  let Some(json) = &options.input_source_map else {
    return Ok(None);
  };

  if !options.source_map {
    return Err(Failure::option("input_source_map needs source_map: true"));
  }

  SourceMap::from_json("/", json)
    .map(Some)
    .map_err(|error| Failure::option(format!("Invalid input source map: {error}")))
}

fn new_source_map(options: &TransformOptions) -> Option<SourceMap> {
  options
    .source_map
    .then(|| SourceMap::new(options.project_root.as_deref().unwrap_or("/")))
}

fn serialize_source_map(
  source_map: Option<SourceMap>,
  input_source_map: Option<SourceMap>,
) -> Result<Option<String>, Failure> {
  let Some(mut source_map) = source_map else {
    return Ok(None);
  };

  if let Some(mut input_source_map) = input_source_map {
    source_map
      .extends(&mut input_source_map)
      .map_err(|error| Failure::option(format!("Invalid input source map: {error}")))?;
  }

  source_map
    .to_json(None)
    .map(Some)
    .map_err(|error| Failure::internal(format!("Failed to serialize source map: {error}")))
}

fn transform_source(code: &str, options: &TransformOptions) -> Result<TransformResult, Failure> {
  let filename = options.filename.clone().unwrap_or_default();
  let input_source_map = read_input_source_map(options)?;
  let css_modules = match &options.css_modules {
    Some(modules) => Some(modules.to_config().map_err(Failure::option)?),
    None => None,
  };

  let collected = Arc::new(RwLock::new(Vec::new()));

  let parser_options = ParserOptions {
    filename: filename.clone(),
    css_modules,
    error_recovery: options.error_recovery,
    warnings: Some(collected.clone()),
    ..ParserOptions::default()
  };

  let mut stylesheet =
    StyleSheet::parse(code, parser_options).map_err(|error| Failure::parse(Diagnostic::from_error(&error)))?;

  if let Some(fragment) = &options.scope {
    let mut scoper = Scoper::parse(fragment).map_err(Failure::option)?;

    stylesheet
      .visit(&mut scoper)
      .map_err(|error| Failure::internal(format!("Failed to scope stylesheet: {error:?}")))?;
  }

  let targets = options.to_targets().map_err(Failure::option)?;

  stylesheet
    .minify(MinifyOptions {
      targets,
      ..MinifyOptions::default()
    })
    .map_err(|error| Failure::internal(format!("Failed to minify: {error}")))?;

  let mut source_map = new_source_map(options);

  if let Some(source_map) = &mut source_map {
    source_map.add_source(&filename);
    source_map
      .set_source_content(0, code)
      .map_err(|error| Failure::internal(format!("Failed to add source: {error}")))?;
  }

  let printed = stylesheet
    .to_css(PrinterOptions {
      minify: options.minify,
      source_map: source_map.as_mut(),
      project_root: options.project_root.as_deref(),
      targets,
      analyze_dependencies: None,
      pseudo_classes: None,
    })
    .map_err(|error| Failure::internal(format!("Failed to print: {error}")))?;

  let map = serialize_source_map(source_map, input_source_map)?;

  let exports = printed.exports.map(|exports| {
    exports
      .into_iter()
      .map(|(local, export)| (local, export.name))
      .collect::<HashMap<String, String>>()
  });

  let warnings = collected
    .read()
    .map(|warnings| warnings.iter().map(Diagnostic::from_error).collect())
    .unwrap_or_default();

  Ok(TransformResult {
    code: printed.code,
    exports,
    map,
    warnings,
  })
}

fn bundle_source(path: &str, options: &TransformOptions) -> Result<TransformResult, Failure> {
  let css_modules = match &options.css_modules {
    Some(modules) => Some(modules.to_config().map_err(Failure::option)?),
    None => None,
  };

  let provider = FileProvider::new();
  let collected = Arc::new(RwLock::new(Vec::new()));

  let parser_options = ParserOptions {
    css_modules,
    error_recovery: options.error_recovery,
    warnings: Some(collected.clone()),
    ..ParserOptions::default()
  };

  let mut bundler = Bundler::new(&provider, None, parser_options);

  let mut stylesheet = bundler
    .bundle(std::path::Path::new(path))
    .map_err(|error| match &error.kind {
      BundleErrorKind::ParserError(_) => Failure::parse(Diagnostic::from_error(&error)),
      _ => Failure::bundle(Diagnostic::from_error(&error)),
    })?;

  if let Some(fragment) = &options.scope {
    let mut scoper = Scoper::parse(fragment).map_err(Failure::option)?;

    stylesheet
      .visit(&mut scoper)
      .map_err(|error| Failure::internal(format!("Failed to scope stylesheet: {error:?}")))?;
  }

  let targets = options.to_targets().map_err(Failure::option)?;

  stylesheet
    .minify(MinifyOptions {
      targets,
      ..MinifyOptions::default()
    })
    .map_err(|error| Failure::internal(format!("Failed to minify: {error}")))?;

  let mut source_map = new_source_map(options);

  if let Some(source_map) = &mut source_map {
    for source in &stylesheet.sources {
      let content = std::fs::read_to_string(source).map_err(|error| Failure::bundle(format!("{source}: {error}")))?;
      let index = source_map.add_source(source);

      source_map
        .set_source_content(index as usize, &content)
        .map_err(|error| Failure::internal(format!("Failed to add source: {error}")))?;
    }
  }

  let printed = stylesheet
    .to_css(PrinterOptions {
      minify: options.minify,
      source_map: source_map.as_mut(),
      project_root: options.project_root.as_deref(),
      targets,
      ..PrinterOptions::default()
    })
    .map_err(|error| Failure::internal(format!("Failed to print: {error}")))?;

  let map = serialize_source_map(source_map, None)?;

  let exports = printed.exports.map(|exports| {
    exports
      .into_iter()
      .map(|(local, export)| (local, export.name))
      .collect::<HashMap<String, String>>()
  });

  let warnings = collected
    .read()
    .map(|warnings| warnings.iter().map(Diagnostic::from_error).collect())
    .unwrap_or_default();

  Ok(TransformResult {
    code: printed.code,
    exports,
    map,
    warnings,
  })
}

fn transform_attribute(code: &str, options: &TransformOptions) -> Result<TransformResult, Failure> {
  let parser_options = ParserOptions {
    filename: options.filename.clone().unwrap_or_default(),
    error_recovery: options.error_recovery,
    ..ParserOptions::default()
  };

  let mut attribute =
    StyleAttribute::parse(code, parser_options).map_err(|error| Failure::parse(Diagnostic::from_error(&error)))?;

  let targets = options.to_targets().map_err(Failure::option)?;

  attribute.minify(MinifyOptions {
    targets,
    ..MinifyOptions::default()
  });

  let printed = attribute
    .to_css(PrinterOptions {
      minify: options.minify,
      targets,
      ..PrinterOptions::default()
    })
    .map_err(|error| Failure::internal(format!("Failed to print: {error}")))?;

  Ok(TransformResult {
    code: printed.code,
    exports: None,
    map: None,
    warnings: Vec::new(),
  })
}

fn to_result(outcome: Result<impl serde::Serialize, Failure>) -> LightningCssResult {
  match outcome {
    Ok(result) => match serde_json::to_string(&result) {
      Ok(json) => LightningCssResult::ok(json),
      Err(error) => LightningCssResult::err(Failure::internal(format!("Failed to serialize result: {error}"))),
    },
    Err(failure) => LightningCssResult::err(failure),
  }
}

fn guarded(call: impl FnOnce() -> LightningCssResult) -> LightningCssResult {
  match catch_unwind(AssertUnwindSafe(call)) {
    Ok(result) => result,
    Err(payload) => LightningCssResult::err(Failure::panic(panic_message(&*payload))),
  }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
  payload
    .downcast_ref::<&str>()
    .map(|message| (*message).to_string())
    .or_else(|| payload.downcast_ref::<String>().cloned())
    .unwrap_or_else(|| "Lightning CSS panicked".to_string())
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_transform(
  code: *const c_char,
  options_json: *const c_char,
) -> LightningCssResult {
  let code = match borrow_str(code, "code") {
    Ok(code) => code,
    Err(failure) => return LightningCssResult::err(failure),
  };

  let options = match borrow_options(options_json) {
    Ok(options) => options,
    Err(failure) => return LightningCssResult::err(failure),
  };

  guarded(|| to_result(transform_source(code, &options)))
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_parse(code: *const c_char, options_json: *const c_char) -> LightningCssResult {
  let code = match borrow_str(code, "code") {
    Ok(code) => code,
    Err(failure) => return LightningCssResult::err(failure),
  };

  let options = match borrow_options(options_json) {
    Ok(options) => options,
    Err(failure) => return LightningCssResult::err(failure),
  };

  guarded(|| to_result(parse_source(code, &options)))
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_transform_style_attribute(
  code: *const c_char,
  options_json: *const c_char,
) -> LightningCssResult {
  let code = match borrow_str(code, "code") {
    Ok(code) => code,
    Err(failure) => return LightningCssResult::err(failure),
  };

  let options = match borrow_options(options_json) {
    Ok(options) => options,
    Err(failure) => return LightningCssResult::err(failure),
  };

  guarded(|| to_result(transform_attribute(code, &options)))
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_bundle(path: *const c_char, options_json: *const c_char) -> LightningCssResult {
  let path = match borrow_str(path, "path") {
    Ok(path) => path,
    Err(failure) => return LightningCssResult::err(failure),
  };

  let options = match borrow_options(options_json) {
    Ok(options) => options,
    Err(failure) => return LightningCssResult::err(failure),
  };

  guarded(|| to_result(bundle_source(path, &options)))
}

#[no_mangle]
pub extern "C" fn lightningcss_panic_for_test() -> LightningCssResult {
  let previous = std::panic::take_hook();

  std::panic::set_hook(Box::new(|_| {}));

  let result = guarded(|| panic!("a deliberate panic"));

  std::panic::set_hook(previous);

  result
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_version() -> *mut c_char {
  into_c_string(VERSION)
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_lightningcss_version() -> *mut c_char {
  into_c_string(LIGHTNINGCSS_VERSION)
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_string_free(value: *mut c_char) {
  if !value.is_null() {
    drop(CString::from_raw(value));
  }
}

#[no_mangle]
pub unsafe extern "C" fn lightningcss_result_free(result: LightningCssResult) {
  lightningcss_string_free(result.value);
  lightningcss_string_free(result.error);
}
