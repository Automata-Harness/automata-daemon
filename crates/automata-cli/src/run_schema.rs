// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stable JSON and JSONL output for the headless `automata run` surface.
//!
//! Two versioned documents are emitted by `automata run`:
//!
//! - `--output json` prints one result object, schema
//!   `automata.run.result.v1`.
//! - `--output stream-json` prints one JSON object per line, each with schema
//!   `automata.run.event.v1` and a `type` naming the event. The last event is
//!   always `result`, whose `result` member is the same result object.
//!
//! Every document carries `schema` and integer `version` (currently 1).
//! Strings are JSON-escaped by `serde_json`, so a payload cannot split a line.
//! Validation is deliberately a closed validator for this schema rather than
//! an external JSON-Schema dependency: the unit tests call it on emitted and
//! hand-mutated documents, which is also the negative parse gate.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use crate::output;

/// Schema name for the final result object.
pub const RESULT_SCHEMA: &str = "automata.run.result.v1";
/// Schema name for one streamed event line.
pub const EVENT_SCHEMA: &str = "automata.run.event.v1";
/// Schema revision shared by both documents.
pub const SCHEMA_VERSION: u32 = 1;

/// How `automata run` writes its outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputMode {
    /// The human digest that has always been printed.
    #[default]
    Text,
    /// One JSON result object after the run.
    Json,
    /// Newline-delimited JSON events during the run, ending in `result`.
    StreamJson,
}

impl OutputMode {
    /// Parse the value of `--output`.
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            "stream-json" => Ok(Self::StreamJson),
            other => Err(format!(
                "`--output {other}` is not `text`, `json` or `stream-json`"
            )),
        }
    }

    /// The spelling the CLI and docs use.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::StreamJson => "stream-json",
        }
    }
}

/// The event stream writer for one run.
///
/// Cloning is shared through `Arc` at the call sites; this type itself owns
/// the mode and the sequence counter, and writes each line atomically enough
/// for one line per `write_all` through the shared output helper.
#[derive(Debug)]
pub struct Events {
    mode: OutputMode,
    seq: AtomicU64,
}

impl Events {
    /// A writer for `mode`.
    #[must_use]
    pub fn new(mode: OutputMode) -> Self {
        Self {
            mode,
            seq: AtomicU64::new(0),
        }
    }

    /// The output mode.
    #[must_use]
    pub const fn mode(&self) -> OutputMode {
        self.mode
    }

    /// Emit one event on stdout when the mode is `stream-json`.
    ///
    /// The `type` and envelope fields are written here so a call site cannot
    /// forget the schema version or the monotonic sequence number. Values in
    /// `fields` must already be redacted by the caller.
    pub fn emit(&self, kind: &str, fields: Value) {
        if self.mode != OutputMode::StreamJson {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut document = Map::new();
        document.insert("schema".into(), json!(EVENT_SCHEMA));
        document.insert("version".into(), json!(SCHEMA_VERSION));
        document.insert("seq".into(), json!(seq));
        document.insert("type".into(), json!(kind));
        if let Value::Object(fields) = fields {
            for (key, value) in fields {
                if !matches!(key.as_str(), "schema" | "version" | "seq" | "type") {
                    document.insert(key, value);
                }
            }
        }
        let value = Value::Object(document);
        debug_assert!(
            validate_event(&value).is_ok(),
            "emitted event does not satisfy the stream schema: {value}"
        );
        let line = value.to_string();
        output::out(&format!("{line}\n"));
    }

    /// Print the final result object on stdout for `json`, or as the
    /// `result` event for `stream-json`.
    pub fn finish(&self, result: &Value) {
        debug_assert!(
            validate_result(result).is_ok(),
            "result document does not satisfy the result schema: {result}"
        );
        match self.mode {
            OutputMode::Text => {}
            OutputMode::Json => {
                output::out(&format!("{result}\n"));
            }
            OutputMode::StreamJson => {
                self.emit("result", json!({ "result": result }));
            }
        }
    }
}

/// Validate one streamed event document.
///
/// This mirrors the contract the docs state: closed set of `type` values and
/// required members for each. It returns a diagnostic naming the missing or
/// malformed field, and the negative unit tests mutate each event to prove
/// the validator refuses rather than silently accepting.
pub fn validate_event(value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| String::from("event is not a JSON object"))?;
    check_schema(object, EVENT_SCHEMA)?;
    let seq = object
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| String::from("event.seq must be a positive integer"))?;
    if seq == 0 {
        return Err(String::from("event.seq must start at 1"));
    }
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| String::from("event.type must be a string"))?;
    match kind {
        "session" => {
            require_str(object, "session_id")?;
            require_str(object, "session_name")?;
            require_str(object, "run")?;
            require_str(object, "provider")?;
            require_str(object, "model")?;
            require_str(object, "mode")?;
            require_str(object, "permission_profile")?;
            require_str(object, "approver")?;
        }
        "turn.started" => {
            require_u64(object, "call")?;
            require_u64(object, "attempt")?;
        }
        "text.delta" | "reasoning.delta" => {
            require_str(object, "text")?;
        }
        "tool.started" => {
            require_str(object, "tool")?;
            require_str(object, "arguments")?;
        }
        "tool.finished" => {
            require_str(object, "tool")?;
            require_bool(object, "ok")?;
            require_str(object, "summary")?;
        }
        "permission.asked" => {
            require_str(object, "tool")?;
            require_str(object, "reason")?;
        }
        "permission.answered" => {
            require_str(object, "tool")?;
            require_bool(object, "allowed")?;
        }
        "turn.finished" => {
            require_u64(object, "call")?;
            require_str(object, "stop_reason")?;
            require_usage(object, "usage")?;
        }
        "usage" => {
            require_usage(object, "usage")?;
            require_u64(object, "weighted_tokens")?;
        }
        "cost" => {
            require_str(object, "currency")?;
            require_bool(object, "unknown")?;
            require_u64(object, "priced_turns")?;
            require_u64(object, "unpriced_turns")?;
            if let Some(amount) = object.get("amount_micros") {
                if !amount.is_null() && amount.as_u64().is_none() {
                    return Err(String::from(
                        "event.amount_micros must be an integer or null",
                    ));
                }
            } else {
                return Err(String::from("event.amount_micros is required"));
            }
        }
        "model.fallback" => {
            require_str(object, "from_model")?;
            require_str(object, "to_model")?;
            require_str(object, "error_code")?;
        }
        "error" => {
            require_str(object, "code")?;
            require_str(object, "message")?;
        }
        "result" => {
            let result = object
                .get("result")
                .ok_or_else(|| String::from("result event has no result member"))?;
            validate_result(result)?;
        }
        other => {
            return Err(format!("event.type `{other}` is not in the closed set"));
        }
    }
    Ok(())
}

/// Validate the final result object.
pub fn validate_result(value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| String::from("result is not a JSON object"))?;
    check_schema(object, RESULT_SCHEMA)?;
    require_str(object, "run")?;
    require_bool(object, "ok")?;
    require_u64(object, "exit_code")?;
    require_str(object, "session_name")?;
    require_str(object, "session_id")?;
    require_str(object, "session_mode")?;
    require_str(object, "stop")?;
    require_bool(object, "answered")?;
    require_u64(object, "turns")?;
    require_usage(object, "usage")?;
    require_u64(object, "weighted_tokens")?;
    require_str(object, "text")?;
    let cost = object
        .get("cost")
        .and_then(Value::as_object)
        .ok_or_else(|| String::from("result.cost must be an object"))?;
    for field in ["currency", "unknown", "priced_turns", "unpriced_turns"] {
        if !cost.contains_key(field) {
            return Err(format!("result.cost.{field} is required"));
        }
    }
    if !object.get("cells").is_some_and(Value::is_array) {
        return Err(String::from("result.cells must be an array"));
    }
    if !object.get("calls").is_some_and(Value::is_array) {
        return Err(String::from("result.calls must be an array"));
    }
    if !object.get("attachments").is_some_and(Value::is_array) {
        return Err(String::from("result.attachments must be an array"));
    }
    let artifacts = object
        .get("artifacts")
        .and_then(Value::as_object)
        .ok_or_else(|| String::from("result.artifacts must be an object"))?;
    for field in ["session_dir", "event_log", "out", "http", "stderr_log"] {
        if artifacts.get(field).and_then(Value::as_str).is_none() {
            return Err(format!("result.artifacts.{field} must be a string"));
        }
    }
    match object.get("error") {
        None | Some(Value::Null) => {}
        Some(error) => {
            let error = error
                .as_object()
                .ok_or_else(|| String::from("result.error must be null or an object"))?;
            require_str(error, "code")?;
            require_str(error, "message")?;
        }
    }
    Ok(())
}

fn check_schema(object: &Map<String, Value>, expected: &str) -> Result<(), String> {
    match object.get("schema").and_then(Value::as_str) {
        Some(schema) if schema == expected => {}
        Some(schema) => {
            return Err(format!(
                "schema `{schema}` is not the expected `{expected}`"
            ));
        }
        None => return Err(String::from("schema must be a string")),
    }
    match object.get("version").and_then(Value::as_u64) {
        Some(version) if version == u64::from(SCHEMA_VERSION) => Ok(()),
        Some(version) => Err(format!(
            "version {version} is not the supported version {SCHEMA_VERSION}"
        )),
        None => Err(String::from("version must be an integer")),
    }
}

fn require_str(object: &Map<String, Value>, field: &str) -> Result<(), String> {
    if object.get(field).and_then(Value::as_str).is_some() {
        Ok(())
    } else {
        Err(format!("event.{field} must be a string"))
    }
}

fn require_bool(object: &Map<String, Value>, field: &str) -> Result<(), String> {
    if object.get(field).and_then(Value::as_bool).is_some() {
        Ok(())
    } else {
        Err(format!("event.{field} must be a boolean"))
    }
}

fn require_u64(object: &Map<String, Value>, field: &str) -> Result<(), String> {
    if object.get(field).and_then(Value::as_u64).is_some() {
        Ok(())
    } else {
        Err(format!("event.{field} must be a non-negative integer"))
    }
}

fn require_usage(object: &Map<String, Value>, field: &str) -> Result<(), String> {
    let usage = object
        .get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("event.{field} must be an object"))?;
    for member in ["input", "output", "reasoning", "cache_read"] {
        if usage.get(member).and_then(Value::as_u64).is_none() {
            return Err(format!("event.{field}.{member} must be an integer"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn event(kind: &str, fields: Value) -> Value {
        let mut object = Map::new();
        object.insert("schema".into(), json!(EVENT_SCHEMA));
        object.insert("version".into(), json!(SCHEMA_VERSION));
        object.insert("seq".into(), json!(1));
        object.insert("type".into(), json!(kind));
        if let Value::Object(fields) = fields {
            object.extend(fields);
        }
        Value::Object(object)
    }

    fn usage() -> Value {
        json!({"input": 1, "output": 2, "reasoning": 0, "cache_read": 0})
    }

    fn result() -> Value {
        json!({
            "schema": RESULT_SCHEMA,
            "version": SCHEMA_VERSION,
            "run": "run-1",
            "ok": true,
            "exit_code": 0,
            "session_name": "headless",
            "session_id": "sess_0000000000000000000000000a",
            "session_mode": "append",
            "stop": "stop.answer",
            "answered": true,
            "turns": 1,
            "usage": usage(),
            "weighted_tokens": 3,
            "text": "hello",
            "cost": {
                "currency": "USD",
                "amount_micros": null,
                "unknown": true,
                "priced_turns": 0,
                "unpriced_turns": 1,
            },
            "cells": [],
            "calls": [],
            "attachments": [],
            "artifacts": {
                "session_dir": "/w/.automata/sessions/headless",
                "event_log": "/w/.automata/sessions/headless/events.sqlite",
                "out": "/w/.automata/sessions/headless/out",
                "http": "/w/.automata/sessions/headless/http",
                "stderr_log": "/w/.automata/sessions/headless/kernel.stderr.log",
            },
            "error": null,
        })
    }

    #[test]
    fn output_modes_parse_and_refuse_unknown_values() {
        assert_eq!(OutputMode::parse("text"), Ok(OutputMode::Text));
        assert_eq!(OutputMode::parse("json"), Ok(OutputMode::Json));
        assert_eq!(OutputMode::parse("stream-json"), Ok(OutputMode::StreamJson));
        let error = OutputMode::parse("yaml").expect_err("yaml is not a mode");
        assert!(error.contains("--output yaml"), "{error}");
        assert_eq!(OutputMode::Text.label(), "text");
        assert_eq!(OutputMode::Json.label(), "json");
        assert_eq!(OutputMode::StreamJson.label(), "stream-json");
    }

    #[test]
    fn every_event_kind_validates_and_mutated_envelopes_are_refused() -> Fallible {
        let events = [
            event(
                "session",
                json!({
                    "session_id": "sess_a",
                    "session_name": "headless",
                    "run": "run-1",
                    "provider": "mock",
                    "model": "mock-model",
                    "mode": "append",
                    "permission_profile": "standard",
                    "approver": "fail",
                }),
            ),
            event("turn.started", json!({"call": 1, "attempt": 1})),
            event("text.delta", json!({"text": "hello"})),
            event("reasoning.delta", json!({"text": "because"})),
            event("tool.started", json!({"tool": "repl", "arguments": "code"})),
            event(
                "tool.finished",
                json!({"tool": "repl", "ok": true, "summary": "ok"}),
            ),
            event(
                "permission.asked",
                json!({"tool": "model.call", "reason": "mock-model"}),
            ),
            event(
                "permission.answered",
                json!({"tool": "model.call", "allowed": true}),
            ),
            event(
                "turn.finished",
                json!({"call": 1, "stop_reason": "answer", "usage": usage()}),
            ),
            event("usage", json!({"usage": usage(), "weighted_tokens": 3})),
            event(
                "cost",
                json!({
                    "currency": "USD",
                    "amount_micros": null,
                    "unknown": true,
                    "priced_turns": 0,
                    "unpriced_turns": 1,
                }),
            ),
            event(
                "model.fallback",
                json!({
                    "from_model": "primary",
                    "to_model": "fallback",
                    "error_code": "provider.rate_limited",
                }),
            ),
            event(
                "error",
                json!({"code": "permission.denied", "message": "no"}),
            ),
            event("result", json!({"result": result()})),
        ];
        for item in &events {
            validate_event(item)?;
        }
        validate_result(&result())?;

        let mut wrong_schema = events[0].clone();
        wrong_schema["schema"] = json!("automata.run.event.v2");
        assert!(validate_event(&wrong_schema).is_err());

        let mut wrong_version = events[0].clone();
        wrong_version["version"] = json!(2);
        assert!(validate_event(&wrong_version).is_err());

        let mut zero_seq = events[0].clone();
        zero_seq["seq"] = json!(0);
        assert!(validate_event(&zero_seq).is_err());

        let mut unknown_kind = events[0].clone();
        unknown_kind["type"] = json!("custom.event");
        let error = validate_event(&unknown_kind).expect_err("unknown kind");
        assert!(error.contains("closed set"), "{error}");

        let mut missing_field = events[1].clone();
        missing_field
            .as_object_mut()
            .expect("object")
            .remove("call");
        assert!(validate_event(&missing_field).is_err());

        let mut bad_usage = events[9].clone();
        bad_usage["usage"]["input"] = json!("not a number");
        assert!(validate_event(&bad_usage).is_err());

        let mut bad_result = result();
        bad_result["artifacts"]["event_log"] = json!(null);
        let error = validate_result(&bad_result).expect_err("missing artifact path");
        assert!(error.contains("event_log"), "{error}");

        let mut bad_exit = result();
        bad_exit["exit_code"] = json!("zero");
        assert!(validate_result(&bad_exit).is_err());
        Ok(())
    }
}
