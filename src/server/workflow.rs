//! The workflow graph the client draws, projected from the one graph and the
//! one run trace.
//!
//! The daemon owns the read: it resolves the workflow layer with
//! `replen_base::replen_config::workflow`, parses the document with `replen_base::replen_plan::workflow` and
//! draws the run with `replen_base::replen_orchestrator::workflow::RunTrace` - the executor's
//! own `RunReport` plus the stamps the host measured. Nothing here defines a
//! second node, edge, retry or transition vocabulary; this module only shapes
//! the one graph into the bounded wire document a client can draw.
//!
//! # Bounded, and honest about the cut
//!
//! A document is capped at [`MAX_NODES`] nodes and [`MAX_EDGES`] edges. The
//! board is far below both; the cap exists so a hostile or accidental document
//! cannot make one frame carry a graph no terminal can draw. When the cap
//! drops something, `total_nodes`/`total_edges` still say how much the layer
//! holds and `cut` is true, so the client says `graph cut at N`.
//!
//! # The trace is optional, and its absence is not a state
//!
//! A daemon whose host has not run a graph yet (A6.20d) has no trace. The view
//! is then the layer's graph with every node `pending` and no run: it never
//! invents a node that ran or a retry that was not spent.

use std::collections::{BTreeMap, BTreeSet};

use replen_base::replen_config::workflow::{WorkflowLayers, WorkflowSource};
use replen_base::replen_orchestrator::workflow::{
    Action, ActionKind, Condition, Edge, EdgeName, Node, NodeKind, Outcome, Refusal, RunTrace,
    Step, StepStamp, Workflow, WorkflowError, WorkflowVocabulary,
};
use replen_base::replen_proto::method::{
    WorkflowEdgeView, WorkflowGraphView, WorkflowNodeView, WorkflowPathEntry, WorkflowRunView,
};

/// The most node cards one `workflow.graph` answer carries.
pub const MAX_NODES: usize = 128;

/// The most edges one `workflow.graph` answer carries.
pub const MAX_EDGES: usize = 256;

/// The workflow a daemon serves when its trace names none.
pub const DEFAULT_WORKFLOW: &str = "board";

/// One resolved document: the typed graph and the layer it came from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Loaded {
    /// The parsed, validated graph.
    pub workflow: Workflow,
    /// The document, its layer, its origin and its content hash.
    pub source: WorkflowSource,
}

/// Resolve and parse the document a run names, or the shipped board.
///
/// A trace's identity names the graph that produced it; a trace without one,
/// or no trace at all, gets [`DEFAULT_WORKFLOW`]. A document that names a base
/// with `include` is loaded as a patch through [`Workflow::load_patch`]: one
/// file, one hash, the effective graph.
///
/// # Errors
///
/// A layer that cannot be read, a name that resolves to no document, and a
/// graph that fails validation are all returned as the layer's or the parser's
/// own message.
pub fn load(
    layers: &WorkflowLayers,
    vocabulary: &WorkflowVocabulary,
    wanted: Option<&str>,
) -> Result<Loaded, String> {
    let name = wanted.unwrap_or(DEFAULT_WORKFLOW);
    let source = layers
        .source(name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("no workflow named `{name}` resolves in this workspace"))?;
    let workflow = parse(&source, layers, vocabulary)?;
    Ok(Loaded { workflow, source })
}

/// Parse one source, applying its base when it is a patch.
fn parse(
    source: &WorkflowSource,
    layers: &WorkflowLayers,
    vocabulary: &WorkflowVocabulary,
) -> Result<Workflow, String> {
    match Workflow::load(&source.text, vocabulary) {
        Ok(workflow) => Ok(workflow),
        Err(WorkflowError::IncludeNotRead { name }) => {
            let base = layers
                .source(&name)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    format!(
                        "workflow `{}` includes `{name}`, which resolves to no document",
                        source.name
                    )
                })?;
            Workflow::load_patch(&base.text, &source.text, vocabulary)
                .map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// The graph and its run, ready for the wire.
pub struct Projection<'a> {
    /// The parsed graph.
    pub workflow: &'a Workflow,
    /// The document's name.
    pub name: String,
    /// The document's content hash.
    pub hash: String,
    /// The layer's word.
    pub layer: String,
    /// The run, when the host has one.
    pub trace: Option<&'a RunTrace>,
    /// The model routing gives each role, for an agent card's detail line.
    pub models: BTreeMap<String, String>,
}

impl Projection<'_> {
    /// Build the bounded wire document.
    #[must_use]
    pub fn view(&self) -> WorkflowGraphView {
        let total_nodes = self.workflow.nodes.len();
        let total_edges = self.workflow.edges.len();
        let nodes: Vec<WorkflowNodeView> = self
            .workflow
            .nodes
            .values()
            .take(MAX_NODES)
            .map(|node| self.node_view(node))
            .collect();
        let edges: Vec<WorkflowEdgeView> = self
            .workflow
            .edges
            .iter()
            .take(MAX_EDGES)
            .map(|edge| self.edge_view(edge))
            .collect();
        WorkflowGraphView {
            workflow: self.name.clone(),
            hash: self.hash.clone(),
            sealed: self.workflow.sealed,
            layer: self.layer.clone(),
            entry: self.workflow.entry.to_string(),
            run: self.trace.map(Self::run_view),
            cut: total_nodes > nodes.len() || total_edges > edges.len(),
            nodes,
            edges,
            total_nodes,
            total_edges,
        }
    }

    fn node_view(&self, node: &Node) -> WorkflowNodeView {
        let id = node.id.as_str();
        let steps: Vec<(&Step, StepStamp)> = self.trace.map_or_default(|trace| {
            trace
                .report
                .steps
                .iter()
                .enumerate()
                .filter(|(_, step)| step.node == id)
                .map(|(index, step)| (step, trace.stamp_of(index)))
                .collect()
        });
        let last = steps.last().copied();
        let (state, reason) = state_of(node, last, self.trace, id);
        let retries = self.trace.map_or(0, |trace| {
            trace
                .retries()
                .iter()
                .filter(|((from, _), _)| from == id)
                .map(|(_, count)| *count)
                .sum()
        });
        let max_retries = self.retry_bound(id);
        let stamps: Vec<StepStamp> = steps.iter().map(|(_, stamp)| *stamp).collect();
        let elapsed_ms = last.and_then(|(_, stamp)| stamp.elapsed_ms());
        let cost = stamps
            .iter()
            .filter_map(|stamp| stamp.cost)
            .reduce(u64::saturating_add);
        let (inputs, outputs) = io_of(&node.actions);
        let (command, role, model, detail) = detail_of(node, &self.models);
        WorkflowNodeView {
            id: id.to_owned(),
            label: node.label.clone().unwrap_or_else(|| id.to_owned()),
            kind: node.kind_name().to_owned(),
            state: state.to_owned(),
            detail,
            command,
            role,
            model,
            retries,
            max_retries,
            elapsed_ms,
            cost,
            inputs,
            outputs,
            reason,
            started_at_ms: last.and_then(|(_, stamp)| stamp.started_at_ms),
            finished_at_ms: last.and_then(|(_, stamp)| stamp.finished_at_ms),
        }
    }

    /// The retry/loop bound leaving `id`, summed over the declared edges.
    fn retry_bound(&self, id: &str) -> u32 {
        self.workflow
            .edges
            .iter()
            .filter(|edge| edge.from.as_str() == id && edge.name.is_loop())
            .map(|edge| edge.max_retries.unwrap_or(0))
            .fold(0, u32::saturating_add)
    }

    fn edge_view(&self, edge: &Edge) -> WorkflowEdgeView {
        let taken_count = self.trace.map_or(0, |trace| {
            trace.taken(edge.from.as_str(), edge.name, edge.to.as_str())
        });
        WorkflowEdgeView {
            from: edge.from.to_string(),
            to: edge.to.to_string(),
            name: edge.name.as_str().to_owned(),
            condition: edge.when.as_ref().map(condition_text),
            max_retries: edge.max_retries,
            taken: taken_count > 0,
            taken_count,
            dashed: dashed(edge.name),
        }
    }

    fn run_view(trace: &RunTrace) -> WorkflowRunView {
        let path = trace
            .report
            .steps
            .iter()
            .map(|step| WorkflowPathEntry {
                node: step.node.clone(),
                edge: step.edge.as_ref().map(|edge| edge.name.clone()),
            })
            .collect();
        let reason = trace
            .report
            .steps
            .iter()
            .rev()
            .find_map(|step| step.stop.as_ref().map(stop_text));
        WorkflowRunView {
            state: trace.state().to_owned(),
            current: trace.current.clone(),
            started_at_ms: trace.started_at_ms,
            finished_at_ms: trace.finished_at_ms,
            path,
            reason,
        }
    }
}

/// The node's state word and the typed reason that explains it.
///
/// `failed` is the end of a bound: the tui-visual-design skill says a
/// `max_retries` end is a failed node with its reason, and that is the stop
/// code the executor records. A refusal is not a failure, so it is `skipped`.
fn state_of(
    node: &Node,
    last: Option<(&Step, StepStamp)>,
    trace: Option<&RunTrace>,
    id: &str,
) -> (&'static str, Option<String>) {
    let Some((step, _)) = last else {
        let running = trace.is_some_and(|trace| trace.current.as_deref() == Some(id));
        if running {
            return (
                if matches!(node.kind, Some(NodeKind::Human(_))) {
                    "waiting"
                } else {
                    "running"
                },
                None,
            );
        }
        return ("pending", None);
    };
    let reason = step.stop.as_ref().map(stop_text);
    let state = match (&step.stop, step.outcome) {
        (Some(refusal), _) if refusal.code == "workflow-bound-reached" => "failed",
        (Some(_) | None, Outcome::Refused) => "skipped",
        (Some(_), _) | (None, Outcome::Failed | Outcome::TimedOut) => "failed",
        (None, _) => "ok",
    };
    (state, reason)
}

/// One stop, as the card's reason line.
fn stop_text(stop: &Refusal) -> String {
    format!("{}: {}", stop.code, stop.message)
}

/// The words the error and retry branches are drawn dashed with.
const fn dashed(name: EdgeName) -> bool {
    matches!(
        name,
        EdgeName::OnError
            | EdgeName::OnRefusal
            | EdgeName::OnTimeout
            | EdgeName::Retry
            | EdgeName::Loop
            | EdgeName::VerdictFail
    )
}

/// One condition, in the document's own words.
fn condition_text(condition: &Condition) -> String {
    match condition {
        Condition::OutputEquals { output, value } => format!("{output} = {value}"),
        Condition::FieldEquals { field, value } => format!("{field} = {value}"),
        Condition::FieldPresent { field } => format!("{field} present"),
    }
}

/// The node's inputs (placeholders and `from`) and outputs (artifact names).
fn io_of(actions: &[Action]) -> (Vec<String>, Vec<String>) {
    let mut inputs: BTreeSet<String> = BTreeSet::new();
    let mut outputs: Vec<String> = Vec::new();
    for action in actions {
        outputs.push(action.output.to_string());
        if let Some(from) = action.from
            && let Some(earlier) =
                actions.get(usize::try_from(from.get().saturating_sub(1)).unwrap_or(usize::MAX))
        {
            inputs.insert(earlier.output.to_string());
        }
        match &action.kind {
            ActionKind::Command { command } | ActionKind::Gate { gate: command } => {
                placeholders(command, &mut inputs);
            }
            ActionKind::Agent { brief, .. } => placeholders(brief, &mut inputs),
            ActionKind::Human { prompt, .. } => placeholders(prompt, &mut inputs),
        }
    }
    outputs.dedup();
    (inputs.into_iter().collect(), outputs)
}

/// Collect `{name}` placeholders from a command or a brief.
fn placeholders(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let name = &after[..close];
        if !name.is_empty()
            && name
                .chars()
                .all(|glyph| glyph.is_ascii_lowercase() || glyph.is_ascii_digit() || glyph == '_')
        {
            out.insert(name.to_owned());
        }
        rest = &after[close + 1..];
    }
}

/// The card's kind-specific line and fields.
fn detail_of(
    node: &Node,
    models: &BTreeMap<String, String>,
) -> (Option<String>, Option<String>, Option<String>, String) {
    match &node.kind {
        Some(NodeKind::Script(script)) => (
            Some(script.command.clone()),
            None,
            None,
            script.command.clone(),
        ),
        Some(NodeKind::Gate(gate)) => (Some(gate.gate.clone()), None, None, gate.gate.clone()),
        Some(NodeKind::Agent(agent)) => {
            let model = models.get(&agent.role).cloned();
            let detail = model.as_ref().map_or_else(
                || format!("{} {}", agent.role, agent.output),
                |model| format!("{} {model}", agent.role),
            );
            (None, Some(agent.role.clone()), model, detail)
        }
        Some(NodeKind::Human(human)) => (None, None, None, human.prompt.clone()),
        None => (None, None, None, node.label.clone().unwrap_or_default()),
    }
}

#[cfg(test)]
pub const PROOF: &str = r#"
version = 1
name = "proof"
sealed = true
entry = "prepare"

[nodes.prepare]
kind = "script"
command = "brief.py {id}"
on_enter = [{ command = "brief.py {id}", output = "brief" }]

[nodes.work]
kind = "agent"
role = "implementer"
brief = "{brief}"
output = "commit"
evidence = "required"
on_enter = [{ agent = { role = "implementer", brief = "{brief}", evidence = "required" }, output = "commit" }]

[nodes.check]
kind = "gate"
gate = "scripts/gates/offline.sh"
on_enter = [{ gate = "scripts/gates/offline.sh", output = "gate" }]
exit = { gate = "green" }

[nodes.review]
kind = "agent"
role = "implementer"
brief = "read {commit}"
output = "verdict"
evidence = "required"
on_enter = [{ agent = { role = "implementer", brief = "read {commit}", evidence = "required", yields_verdict = true }, output = "verdict" }]
exit = { any = [{ verdict = "pass" }, { verdict = "fail" }] }

[nodes.close]
kind = "script"
command = "dispatch.py close {id}"
on_enter = [{ command = "dispatch.py close {id}", output = "close" }]

[nodes.done]
label = "done: no work runs"
state = "closed"

[[edges]]
from = "prepare"
to = "work"
name = "on_success"

[[edges]]
from = "work"
to = "work"
name = "retry"
max_retries = 2

[[edges]]
from = "work"
to = "check"
name = "on_success"

[[edges]]
from = "check"
to = "work"
name = "on_error"
when = { field = "red", present = true }

[[edges]]
from = "check"
to = "review"
name = "on_success"

[[edges]]
from = "review"
to = "work"
name = "loop"
max_retries = 2

[[edges]]
from = "review"
to = "close"
name = "verdict pass"
when = { verdict = "pass" }

[[edges]]
from = "review"
to = "work"
name = "verdict fail"
when = { verdict = "fail" }

[[edges]]
from = "close"
to = "done"
name = "on_success"

[[edges]]
from = "work"
to = "close"
name = "on_timeout"
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    use replen_base::replen_orchestrator::workflow::{
        ActionRecord, EdgeRecord, RunIdentity, RunReport, Step,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn step(node: &str, outcome: Outcome, edge: Option<(&str, &str)>) -> Step {
        Step {
            node: node.to_owned(),
            outcome,
            actions: Vec::<ActionRecord>::new(),
            edge: edge.map(|(name, to)| EdgeRecord {
                name: name.to_owned(),
                to: to.to_owned(),
                actions: Vec::new(),
            }),
            next: edge.map(|(_, to)| to.to_owned()),
            stop: None,
        }
    }

    fn vocabulary() -> WorkflowVocabulary {
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("brief.py");
        vocabulary.insert_command("dispatch.py");
        vocabulary.insert_gate("scripts/gates/offline.sh");
        vocabulary.insert_role("implementer");
        vocabulary.insert_role("reviewer");
        vocabulary
    }

    /// The proof graph and the executor's own trace of it.
    type ProofGraph = (Workflow, RunTrace, BTreeMap<String, String>);

    fn proof_graph() -> Result<ProofGraph, Box<dyn std::error::Error>> {
        let workflow = Workflow::load(PROOF, &vocabulary())?;
        let mut steps = vec![
            step("prepare", Outcome::Succeeded, Some(("on_success", "work"))),
            step("work", Outcome::Failed, Some(("retry", "work"))),
            step("work", Outcome::Succeeded, Some(("on_success", "check"))),
            step("check", Outcome::Failed, Some(("on_error", "work"))),
            step("work", Outcome::Succeeded, Some(("on_success", "check"))),
            step("check", Outcome::Succeeded, Some(("on_success", "review"))),
            step("review", Outcome::Succeeded, Some(("loop", "work"))),
            step("work", Outcome::TimedOut, Some(("on_timeout", "close"))),
            step("close", Outcome::Failed, None),
        ];
        let terminal = steps.last_mut().ok_or("the fixture has a terminal")?;
        terminal.stop = Some(Refusal::new(
            "workflow-command-failed",
            "`dispatch.py close P1.1` exited 1",
        ));
        let report = RunReport {
            identity: RunIdentity::new("proof", "0123456789abcdef", true.into()),
            item_record: "workflow: proof@0123456789abcdef".to_owned(),
            steps,
        };
        let mut trace = RunTrace::from_report(report);
        trace.started_at_ms = Some(1_000);
        trace.stamp(
            0,
            StepStamp {
                started_at_ms: Some(1_000),
                finished_at_ms: Some(1_040),
                cost: Some(10),
            },
        );

        let mut models = BTreeMap::new();
        models.insert("implementer".to_owned(), "deepseek-v4.1-flash".to_owned());
        Ok((workflow, trace, models))
    }

    /// The section counts, the cards and the node-level facts of one graph view.
    fn check_proof_nodes(view: &WorkflowGraphView) {
        assert_eq!(view.workflow, "proof");
        assert_eq!(view.hash, "0123456789abcdef");
        assert!(view.sealed);
        assert_eq!(view.layer, "workspace");
        assert_eq!(view.total_nodes, 6);
        assert_eq!(view.total_edges, 10);
        assert!(!view.cut);

        let card = |id: &str| {
            view.nodes
                .iter()
                .find(|node| node.id == id)
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(card("prepare").state, "ok");
        assert_eq!(card("prepare").elapsed_ms, Some(40));
        assert_eq!(card("prepare").cost, Some(10));
        assert_eq!(card("prepare").inputs, vec!["id".to_owned()]);
        assert_eq!(card("prepare").outputs, vec!["brief".to_owned()]);
        assert_eq!(card("work").state, "failed", "its last entry timed out");
        assert_eq!(card("work").kind, "agent");
        assert_eq!(card("work").role.as_deref(), Some("implementer"));
        assert_eq!(card("work").model.as_deref(), Some("deepseek-v4.1-flash"));
        assert_eq!(card("work").retries, 1, "its declared retry was taken once");
        assert_eq!(card("work").max_retries, 2);
        assert_eq!(
            card("review").retries,
            1,
            "the loop leaves review, so review owns its count"
        );
        assert_eq!(card("review").max_retries, 2);
        assert_eq!(card("check").state, "ok");
        assert_eq!(card("check").kind, "gate");
        assert_eq!(card("check").retries, 0);
        assert_eq!(card("review").state, "ok");
        assert_eq!(
            card("close").state,
            "failed",
            "a failed terminal ends failed"
        );
        assert!(
            card("close")
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("workflow-command-failed")),
            "{:?}",
            card("close").reason
        );
        assert_eq!(card("done").state, "pending");
    }

    /// The taken, dashed and bounded edges of one graph view.
    fn check_proof_edges(view: &WorkflowGraphView) {
        let edge = |from: &str, name: &str| {
            view.edges
                .iter()
                .find(|edge| edge.from == from && edge.name == name)
                .cloned()
                .unwrap_or_default()
        };
        assert!(edge("prepare", "on_success").taken);
        assert_eq!(edge("prepare", "on_success").taken_count, 1);
        assert!(!edge("prepare", "on_success").dashed);
        assert!(edge("check", "on_error").dashed);
        assert!(edge("work", "retry").dashed);
        assert_eq!(edge("work", "retry").taken_count, 1);
        assert_eq!(edge("work", "retry").max_retries, Some(2));
        assert!(edge("review", "loop").taken);
        assert_eq!(edge("review", "loop").max_retries, Some(2));
        assert!(edge("work", "on_timeout").dashed);
        assert_eq!(
            edge("review", "verdict pass").condition.as_deref(),
            Some("verdict = pass")
        );
        assert!(!edge("review", "verdict pass").taken);
    }

    /// The run path the trace projects into one graph view.
    fn check_proof_run(view: &WorkflowGraphView) -> TestResult {
        let run = view.run.clone().ok_or("the run is present")?;
        assert_eq!(run.state, "failed");
        assert_eq!(
            run.path
                .iter()
                .map(|entry| entry.node.as_str())
                .collect::<Vec<_>>(),
            vec![
                "prepare", "work", "work", "check", "work", "check", "review", "work", "close"
            ]
        );
        assert_eq!(run.path[0].edge.as_deref(), Some("on_success"));
        assert!(run.reason.is_some());
        Ok(())
    }

    #[test]
    fn a_fixture_graph_carries_every_node_state_retry_and_taken_edge() -> TestResult {
        let (workflow, trace, models) = proof_graph()?;
        let projection = Projection {
            workflow: &workflow,
            name: "proof".to_owned(),
            hash: "0123456789abcdef".to_owned(),
            layer: "workspace".to_owned(),
            trace: Some(&trace),
            models,
        };
        let view = projection.view();
        check_proof_nodes(&view);
        check_proof_edges(&view);
        check_proof_run(&view)?;
        Ok(())
    }

    #[test]
    fn a_reached_bound_is_a_failed_node_with_the_typed_reason() -> TestResult {
        // The skill's rule: a `max_retries` end is a failed node with the
        // reason, not a node that merely stopped. The executor records the
        // bound as a stop whose code is `workflow-bound-reached`.
        let document = r#"
version = 1
name = "bound"
sealed = true
entry = "work"

[nodes.work]
kind = "script"
command = "dispatch.py status"
on_enter = [{ command = "dispatch.py status", output = "status" }]

[[edges]]
from = "work"
to = "work"
name = "retry"
max_retries = 2
"#;
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        let workflow = Workflow::load(document, &vocabulary)?;
        let mut step = step("work", Outcome::Succeeded, None);
        step.stop = Some(Refusal::new(
            "workflow-bound-reached",
            "node `work` reached the `retry` bound of 2",
        ));
        let report = RunReport {
            identity: RunIdentity::new("bound", "0", true.into()),
            item_record: "workflow: bound@0".to_owned(),
            steps: vec![step],
        };
        let view = Projection {
            workflow: &workflow,
            name: "bound".to_owned(),
            hash: "0".to_owned(),
            layer: "workspace".to_owned(),
            trace: Some(&RunTrace::from_report(report)),
            models: BTreeMap::new(),
        }
        .view();
        let card = view.nodes.first().ok_or("the node is drawn")?;
        assert_eq!(card.state, "failed");
        assert!(
            card.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("workflow-bound-reached"))
        );
        assert_eq!(
            view.run.as_ref().map(|run| run.state.as_str()),
            Some("failed")
        );
        Ok(())
    }

    #[test]
    fn no_trace_is_a_pending_graph_not_an_invented_run() -> TestResult {
        let document = r#"
version = 1
name = "quiet"
sealed = true
entry = "run"

[nodes.run]
kind = "script"
command = "dispatch.py status"
on_enter = [{ command = "dispatch.py status", output = "status" }]
"#;
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        let workflow = Workflow::load(document, &vocabulary)?;
        let view = Projection {
            workflow: &workflow,
            name: "quiet".to_owned(),
            hash: "0".to_owned(),
            layer: "built-in".to_owned(),
            trace: None,
            models: BTreeMap::new(),
        }
        .view();
        assert!(view.run.is_none());
        assert_eq!(view.nodes[0].state, "pending");
        assert!(!view.cut);
        Ok(())
    }

    #[test]
    fn a_graph_over_the_cap_says_it_was_cut() -> TestResult {
        let mut document =
            String::from("version = 1\nname = \"wide\"\nsealed = true\nentry = \"n0\"\n\n");
        for index in 0..=MAX_NODES {
            let _ = write!(
                document,
                "[nodes.n{index}]\nkind = \"script\"\ncommand = \"dispatch.py status\"\n\
                 on_enter = [{{ command = \"dispatch.py status\", output = \"out{index}\" }}]\n\n"
            );
        }
        for index in 0..MAX_NODES {
            let _ = write!(
                document,
                "[[edges]]\nfrom = \"n{index}\"\nto = \"n{}\"\nname = \"on_success\"\n\n",
                index + 1
            );
        }
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        let workflow = Workflow::load(&document, &vocabulary)?;
        let view = Projection {
            workflow: &workflow,
            name: "wide".to_owned(),
            hash: "0".to_owned(),
            layer: "workspace".to_owned(),
            trace: None,
            models: BTreeMap::new(),
        }
        .view();
        assert!(view.cut);
        assert_eq!(view.nodes.len(), MAX_NODES);
        assert_eq!(view.total_nodes, MAX_NODES + 1);
        Ok(())
    }

    #[test]
    fn a_node_with_no_kind_is_a_record_and_keeps_its_label() -> TestResult {
        let document = r#"
version = 1
name = "record"
sealed = true
entry = "open"

[nodes.open]
kind = "script"
command = "dispatch.py status"
on_enter = [{ command = "dispatch.py status", output = "status" }]

[nodes.closed]
label = "closed: no work runs"
state = "closed"

[[edges]]
from = "open"
to = "closed"
name = "on_success"
"#;
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        let workflow = Workflow::load(document, &vocabulary)?;
        let view = Projection {
            workflow: &workflow,
            name: "record".to_owned(),
            hash: "0".to_owned(),
            layer: "workspace".to_owned(),
            trace: None,
            models: BTreeMap::new(),
        }
        .view();
        let closed = view
            .nodes
            .iter()
            .find(|node| node.id == "closed")
            .ok_or("the record must be drawn")?;
        assert_eq!(closed.kind, "record");
        assert_eq!(closed.label, "closed: no work runs");
        assert_eq!(closed.detail, "closed: no work runs");
        Ok(())
    }

    #[test]
    fn the_card_states_cover_running_waiting_and_skipped() -> TestResult {
        // The three words the proof fixture does not reach: a live script, a
        // live human approval, and an action that refused (a refusal is not a
        // failure, so the card says `skipped` and keeps its reason).
        let document = r#"
version = 1
name = "states"
sealed = true
entry = "agree"

[nodes.agree]
kind = "human"
prompt = "Merge?"
on_enter = [{ human = { prompt = "Merge?", answers = ["yes", "no"] }, output = "answer" }]

[nodes.run]
kind = "script"
command = "dispatch.py status"
on_enter = [{ command = "dispatch.py status", output = "status" }]

[nodes.refuse]
kind = "script"
command = "dispatch.py status"
on_enter = [{ command = "dispatch.py status", output = "status" }]

[[edges]]
from = "agree"
to = "run"
name = "on_success"
when = { answer = "yes" }

[[edges]]
from = "agree"
to = "refuse"
name = "on_refusal"
"#;
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        let workflow = Workflow::load(document, &vocabulary)?;
        let mut report = RunReport {
            identity: RunIdentity::new("states", "0", true.into()),
            item_record: "workflow: states@0".to_owned(),
            steps: vec![Step {
                node: "refuse".to_owned(),
                outcome: Outcome::Refused,
                actions: Vec::new(),
                edge: None,
                next: None,
                stop: None,
            }],
        };
        report.steps[0].stop = Some(Refusal::new("workflow-command-refused", "no"));
        let mut trace = RunTrace::running(report, "run");
        let view = Projection {
            workflow: &workflow,
            name: "states".to_owned(),
            hash: "0".to_owned(),
            layer: "workspace".to_owned(),
            trace: Some(&trace),
            models: BTreeMap::new(),
        }
        .view();
        let card = |id: &str| {
            view.nodes
                .iter()
                .find(|node| node.id == id)
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(card("run").state, "running");
        assert_eq!(card("agree").state, "pending");
        assert_eq!(card("refuse").state, "skipped");
        assert!(
            card("refuse")
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("workflow-command-refused"))
        );
        trace.current = Some("agree".to_owned());
        let view = Projection {
            workflow: &workflow,
            name: "states".to_owned(),
            hash: "0".to_owned(),
            layer: "workspace".to_owned(),
            trace: Some(&trace),
            models: BTreeMap::new(),
        }
        .view();
        assert_eq!(
            view.nodes
                .iter()
                .find(|node| node.id == "agree")
                .map(|node| node.state.as_str()),
            Some("waiting")
        );
        Ok(())
    }

    #[test]
    fn the_shipped_board_is_a_legal_graph() -> TestResult {
        // The node/edge fixture above is only a proof if the layer accepts it;
        // this keeps the test honest if the validator grows a rule.
        let source = replen_base::replen_config::workflow::WorkflowLayers::new()
            .source("board")?
            .ok_or("the built-in board resolves")?;
        let mut vocabulary = WorkflowVocabulary::new();
        vocabulary.insert_command("dispatch.py");
        vocabulary.insert_command("brief.py");
        vocabulary.insert_role("implementer");
        vocabulary.insert_role("reviewer");
        vocabulary.insert_role("planner");
        let board = Workflow::load(&source.text, &vocabulary)?;
        assert_eq!(board.name.as_str(), "board");
        Ok(())
    }
}
