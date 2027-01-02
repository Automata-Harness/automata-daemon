//! `replen workflow`: read a layered workflow and say which layer shaped a node.
//!
//! `replen workflow explain <node>` mirrors `replen config explain`: it prints the
//! node's action list and, for each action, the layer the document came from -
//! built-in, global, workspace or project. The layer is **carried** by
//! [`LoadedWorkflow`] while the document is read, not re-derived by the printer:
//! a patch replaces whole nodes, so the node a person reads is the node one
//! document wrote, and the map is what the loader recorded.
//!
//! # The two files, and what a patch does
//!
//! A whole document declares its own name and replaces the lower one whole. A
//! patch names its base with `include = "<base>"` and replaces whole nodes; the
//! nodes it does not name come from the base document, and every node says
//! which layer wrote it. The graph itself is `replen_base::replen_plan::workflow`'s type; this
//! module adds the layer map and the rendering, never a second node vocabulary.
//!
//! # The gate
//!
//! The effective checkout document and a checkout base are asked of the trust
//! record before either is parsed. A refused document is not explained: it is
//! refused by name with `replen trust accept <artifact>`, the same answer a run
//! gets. The global and built-in layers are the operator's and the harness's and
//! are not gated.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use replen_base::replen_config::{
    TrustError, TrustGate, TrustRefusal, WorkflowGateError, WorkflowLayer, WorkflowLayers,
    WorkflowSource, default_trust_path,
};
use replen_base::replen_plan::workflow::{
    Action, ActionIndex, Edge, EdgeName, Node, NodeId, Workflow, WorkflowError,
};

use crate::cli::output;

/// The usage text.
pub const USAGE: &str = "\
usage: replen workflow <verb> [options]

verbs:
  explain <node>       print a node's actions and the layer each came from

options:
  --workflow <name>    the workflow document (default: board)
  --root <dir>         the workspace root (default: the current directory)
  --project <name>     add a project layer, <root>/<marker>/projects/<name>
  -h, --help           this text
";

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Explain one node.
    Explain {
        /// The node identifier.
        node: String,
    },
    /// Print the usage text.
    Help,
}

/// Why the command line did not parse.
#[derive(Debug, PartialEq, Eq)]
pub struct UsageError(
    /// What to tell the operator.
    pub String,
);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Everything the command line contributed.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// The verb.
    pub command: Command,
    /// The workflow name.
    pub workflow: String,
    /// The workspace root.
    pub root: PathBuf,
    /// The project layer, when one was named.
    pub project: Option<String>,
}

/// Parse the arguments after `replen workflow`.
pub fn parse<I, S>(args: I) -> Result<Invocation, UsageError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    let verb = args.next().map(|arg| arg.as_ref().to_owned());
    let mut root: Option<PathBuf> = None;
    let mut project: Option<String> = None;
    let mut workflow = String::from("board");
    let mut positional: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        match arg {
            "-h" | "--help" => {
                return Ok(Invocation {
                    command: Command::Help,
                    workflow,
                    root: root.unwrap_or_else(current_dir),
                    project,
                });
            }
            "--root" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--root needs a directory".to_owned()))?;
                root = Some(PathBuf::from(value.as_ref()));
            }
            "--project" => {
                let value = args
                    .next()
                    .ok_or_else(|| UsageError("--project needs a name".to_owned()))?;
                project = Some(value.as_ref().to_owned());
            }
            "--workflow" => {
                args.next()
                    .ok_or_else(|| UsageError("--workflow needs a name".to_owned()))?
                    .as_ref()
                    .clone_into(&mut workflow);
            }
            other if other.starts_with("--") => {
                return Err(UsageError(format!("unknown option `{other}`")));
            }
            other => positional.push(other.to_owned()),
        }
    }

    let command = match verb.as_deref() {
        Some("explain") => {
            let node = positional.into_iter().next().ok_or_else(|| {
                UsageError(
                    "explain needs a node, for example `replen workflow explain in-review`"
                        .to_owned(),
                )
            })?;
            Command::Explain { node }
        }
        Some("-h" | "--help") => Command::Help,
        Some(other) => return Err(UsageError(format!("unknown verb `{other}`"))),
        None => {
            return Err(UsageError(
                "workflow needs a verb: `replen workflow explain <node>`".to_owned(),
            ));
        }
    };
    Ok(Invocation {
        command,
        workflow,
        root: root.unwrap_or_else(current_dir),
        project,
    })
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Run the command and return the process exit code.
pub fn run(invocation: &Invocation) -> ExitCode {
    match &invocation.command {
        Command::Help => {
            output::out(USAGE);
            ExitCode::SUCCESS
        }
        Command::Explain { node } => match explain(invocation, node) {
            Ok(rendered) => {
                output::out(&format!("{rendered}\n"));
                ExitCode::SUCCESS
            }
            Err(error) => {
                output::err(&format!("replen workflow explain: {error}\n"));
                ExitCode::FAILURE
            }
        },
    }
}

/// Why `workflow explain` could not answer.
#[derive(Debug)]
pub enum ExplainError {
    /// A layer could not be read.
    Config(replen_base::replen_config::ConfigError),
    /// The trust record refused a checkout document.
    Refused(TrustRefusal),
    /// The trust record could not be read.
    Trust(TrustError),
    /// The typed graph refused the document.
    Workflow(WorkflowError),
    /// The workflow does not declare the name the operator asked for.
    Unknown {
        /// The name that was asked for.
        name: String,
        /// The definitions the layers do hold.
        known: Vec<String>,
    },
    /// The node is not in the loaded graph.
    UnknownNode {
        /// The node that was asked for.
        node: String,
        /// The nodes the graph holds.
        known: Vec<String>,
    },
    /// A patch names a base no lower layer declares as a regular document.
    PatchBase {
        /// The patch.
        patch: String,
        /// The base it names.
        include: String,
    },
}

impl std::fmt::Display for ExplainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => write!(f, "{error}"),
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::Trust(error) => write!(f, "{error}"),
            Self::Workflow(error) => write!(f, "{error}"),
            Self::Unknown { name, known } => write!(
                f,
                "no layer declares workflow `{name}`; it declares [{}]",
                known.join(", ")
            ),
            Self::UnknownNode { node, known } => {
                write!(f, "no node `{node}`; the graph has [{}]", known.join(", "))
            }
            Self::PatchBase { patch, include } => write!(
                f,
                "the patch `{patch}` includes `{include}`, and no lower layer declares that base \
                 as a whole document"
            ),
        }
    }
}

impl std::error::Error for ExplainError {}

impl From<replen_base::replen_config::ConfigError> for ExplainError {
    fn from(error: replen_base::replen_config::ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<TrustError> for ExplainError {
    fn from(error: TrustError) -> Self {
        Self::Trust(error)
    }
}

impl From<WorkflowError> for ExplainError {
    fn from(error: WorkflowError) -> Self {
        Self::Workflow(error)
    }
}

impl From<WorkflowGateError> for ExplainError {
    fn from(error: WorkflowGateError) -> Self {
        match error {
            WorkflowGateError::Config(error) => Self::Config(error),
            WorkflowGateError::Trust(error) => Self::Trust(error),
        }
    }
}

/// One workflow, its graph and the layer every piece came from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LoadedWorkflow {
    /// The typed graph.
    pub workflow: Workflow,
    /// The layer each node came from.
    pub node_layers: BTreeMap<NodeId, WorkflowLayer>,
    /// The layer each edge came from.
    pub edge_layers: BTreeMap<(NodeId, EdgeName), WorkflowLayer>,
    /// The layer each node action came from, keyed by node and 0-based index.
    pub action_layers: BTreeMap<(NodeId, usize), WorkflowLayer>,
    /// The effective document's layer, origin, pin and change hash.
    pub layer: WorkflowLayer,
    pub origin: String,
    pub pin: String,
    pub hash: String,
}

impl LoadedWorkflow {
    /// The node's explanation, with each action's carried layer.
    #[must_use]
    pub fn node(&self, node: &NodeId) -> Option<NodeExplanation<'_>> {
        let value = self.workflow.node(node)?;
        let actions: Vec<(&Action, WorkflowLayer)> = value
            .actions
            .iter()
            .enumerate()
            .map(|(index, action)| {
                let layer = self
                    .action_layers
                    .get(&(node.clone(), index))
                    .copied()
                    .unwrap_or(self.layer);
                (action, layer)
            })
            .collect();
        Some(NodeExplanation {
            node: value,
            layer: self.node_layers.get(node).copied().unwrap_or(self.layer),
            actions,
        })
    }

    /// The edges leaving `node`, with their layers.
    #[must_use]
    pub fn edges(&self, node: &NodeId) -> Vec<(&Edge, WorkflowLayer)> {
        self.workflow
            .edges_from(node)
            .into_iter()
            .map(|edge| {
                let layer = self
                    .edge_layers
                    .get(&(edge.from.clone(), edge.name))
                    .copied()
                    .unwrap_or(self.layer);
                (edge, layer)
            })
            .collect()
    }
}

/// One node and the layer of each action.
#[derive(Debug)]
pub struct NodeExplanation<'a> {
    /// The node.
    pub node: &'a Node,
    /// The layer the node's own document came from.
    pub layer: WorkflowLayer,
    /// The actions, each with its carried layer.
    pub actions: Vec<(&'a Action, WorkflowLayer)>,
}

/// Explain one node of one layered workflow.
pub fn explain(invocation: &Invocation, node: &str) -> Result<String, ExplainError> {
    let layers = layers(invocation);
    let trust_path = default_trust_path();
    let gate = match trust_path {
        Some(path) => TrustGate::new(&invocation.root, &path)?,
        None => TrustGate::empty(&invocation.root)?,
    };
    let loaded = load(&layers, &gate, &invocation.workflow)?;
    let id = NodeId::parse(node)?;
    let explanation = loaded.node(&id).ok_or_else(|| ExplainError::UnknownNode {
        node: node.to_owned(),
        known: loaded
            .workflow
            .nodes
            .keys()
            .map(ToString::to_string)
            .collect(),
    })?;
    Ok(render(&loaded, &explanation, &loaded.edges(&id)))
}

/// The layer set an invocation names.
pub fn layers(invocation: &Invocation) -> WorkflowLayers {
    invocation.project.as_ref().map_or_else(
        || WorkflowLayers::for_workspace(&invocation.root),
        |project| WorkflowLayers::for_project(&invocation.root, project),
    )
}

/// Read the named workflow and carry every piece's layer.
pub fn load(
    layers: &WorkflowLayers,
    gate: &TrustGate,
    name: &str,
) -> Result<LoadedWorkflow, ExplainError> {
    let candidates = layers.candidates(name)?;
    let effective = candidates
        .last()
        .cloned()
        .ok_or_else(|| ExplainError::Unknown {
            name: name.to_owned(),
            known: layers
                .resolve()
                .map_or_default(|definitions| definitions.keys().cloned().collect()),
        })?;
    refuse_if_checkout(&effective, gate)?;

    if effective.is_patch() {
        let patch = Workflow::from_patch_str(&effective.text)?;
        let base = candidates
            .iter()
            .rev()
            .skip(1)
            .find(|candidate| candidate.name == patch.include.as_str())
            .cloned()
            .ok_or_else(|| ExplainError::PatchBase {
                patch: effective.name.clone(),
                include: patch.include.to_string(),
            })?;
        if base.is_patch() {
            return Err(ExplainError::PatchBase {
                patch: effective.name,
                include: patch.include.to_string(),
            });
        }
        refuse_if_checkout(&base, gate)?;
        let base_graph = Workflow::from_toml_str(&base.text)?;
        let patch_nodes = patch.nodes.keys().cloned().collect::<Vec<_>>();
        let edge_layer = if patch.edges.is_some() {
            EdgeLayer::Effective
        } else {
            EdgeLayer::Base
        };
        let graph = patch.apply(&base_graph)?;
        Ok(with_layers(
            graph,
            &base,
            &effective,
            &patch_nodes,
            edge_layer,
        ))
    } else {
        let graph = Workflow::from_toml_str(&effective.text)?;
        Ok(with_layers(
            graph,
            &effective,
            &effective,
            &[],
            EdgeLayer::Base,
        ))
    }
}

/// Refuse a checkout source before parsing it.
fn refuse_if_checkout(source: &WorkflowSource, gate: &TrustGate) -> Result<(), ExplainError> {
    if let Some(artifact) = source.artifact(gate)? {
        gate.refuse(&artifact).map_err(ExplainError::Refused)?;
    }
    Ok(())
}

/// Build the loaded value from the effective graph and the two documents.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeLayer {
    Base,
    Effective,
}

fn with_layers(
    workflow: Workflow,
    base: &WorkflowSource,
    effective: &WorkflowSource,
    patch_nodes: &[NodeId],
    edge_layer: EdgeLayer,
) -> LoadedWorkflow {
    let mut node_layers = BTreeMap::new();
    let mut edge_layers = BTreeMap::new();
    let mut action_layers = BTreeMap::new();
    let patched: std::collections::BTreeSet<&NodeId> = patch_nodes.iter().collect();
    for (id, node) in &workflow.nodes {
        let layer = if patched.contains(id) {
            effective.layer
        } else {
            base.layer
        };
        node_layers.insert(id.clone(), layer);
        for index in 0..node.actions.len() {
            action_layers.insert((id.clone(), index), layer);
        }
    }
    for edge in &workflow.edges {
        let layer = if edge_layer == EdgeLayer::Effective {
            effective.layer
        } else {
            base.layer
        };
        edge_layers.insert((edge.from.clone(), edge.name), layer);
    }
    LoadedWorkflow {
        workflow,
        node_layers,
        edge_layers,
        action_layers,
        layer: effective.layer,
        origin: effective.origin.to_string(),
        pin: replen_base::replen_config::pin(effective.text.as_bytes()),
        hash: effective.hash.clone(),
    }
}

/// Render the node, its actions and the layer each came from.
fn render(
    loaded: &LoadedWorkflow,
    explanation: &NodeExplanation<'_>,
    edges: &[(&Edge, WorkflowLayer)],
) -> String {
    let node = explanation.node;
    let mut out = format!(
        "workflow {} from {} ({})\n  pin {} hash {}\nnode {} ({}, layer {})",
        loaded.workflow.name,
        loaded.layer.as_str(),
        loaded.origin,
        &loaded.pin[..16.min(loaded.pin.len())],
        loaded.hash,
        node.id,
        node.kind_name(),
        explanation.layer.as_str()
    );
    if node.actions.is_empty() {
        out.push_str("\n  actions (none)");
    }
    for (index, (action, layer)) in explanation.actions.iter().enumerate() {
        let _ = write!(
            out,
            "\n  {}. {:<14} layer {}",
            index + 1,
            action_word(action),
            layer.as_str()
        );
        let _ = write!(out, "  {}", action_field(action));
        if let Some(from) = action.from {
            let _ = write!(out, "  from {}", ActionIndex::get(from));
        }
        let _ = write!(out, "  -> {}", action.output);
    }
    for (edge, layer) in edges {
        let _ = write!(
            out,
            "\n  {} --{}--> {}  layer {}",
            edge.from,
            edge.name.as_str(),
            edge.to,
            layer.as_str()
        );
    }
    out
}

/// The one-word shape of an action.
const fn action_word(action: &Action) -> &'static str {
    match &action.kind {
        replen_base::replen_plan::workflow::ActionKind::Command { .. } => "command",
        replen_base::replen_plan::workflow::ActionKind::Agent { .. } => "agent",
        replen_base::replen_plan::workflow::ActionKind::Gate { .. } => "gate",
        replen_base::replen_plan::workflow::ActionKind::Human { .. } => "human",
    }
}

/// The action's own text, on the same line as its layer.
const fn action_field(action: &Action) -> &str {
    match &action.kind {
        replen_base::replen_plan::workflow::ActionKind::Command { command } => command.as_str(),
        replen_base::replen_plan::workflow::ActionKind::Agent { role, .. } => role.as_str(),
        replen_base::replen_plan::workflow::ActionKind::Gate { gate } => gate.as_str(),
        replen_base::replen_plan::workflow::ActionKind::Human { prompt, .. } => prompt.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use replen_base::replen_testkit::TempDir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(name: &str) -> TempDir {
        match TempDir::new(name) {
            Ok(directory) => directory,
            Err(error) => panic!("the fixture must be creatable: {error}"),
        }
    }

    fn write(directory: &Path, file: &str, text: &str) -> TestResult {
        std::fs::create_dir_all(directory)?;
        std::fs::write(directory.join(file), text)?;
        Ok(())
    }

    /// A base document: two nodes, the second one the same node the patch
    /// replaces.
    const BOARD: &str = "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
        [nodes.run]\nkind = \"script\"\ncommand = \"dispatch.py start {id}\"\n\
        on_enter = [{ command = \"dispatch.py start {id}\", output = \"start\" }]\n\
        [nodes.review]\nkind = \"script\"\ncommand = \"dispatch.py review {id}\"\n\
        on_enter = [{ command = \"dispatch.py review {id}\", output = \"review\" }]\n";

    /// The patch the workspace layer writes: the same node id, a new action.
    const PATCH: &str = "version = 1\nname = \"board\"\nsealed = true\nentry = \"run\"\n\
        include = \"board\"\n\
        [nodes.review]\nkind = \"gate\"\ngate = \"scripts/gates/offline.sh\"\n\
        on_enter = [{ gate = \"scripts/gates/offline.sh\", output = \"gate\" }]\n";

    #[test]
    fn the_layer_of_every_action_is_carried_by_the_loader() -> TestResult {
        let root = temp("workflow-explain");
        let store = temp("workflow-explain-store");
        let global = root.join("global");
        let workspace = root.join("workspace");
        write(&global, "board.toml", BOARD)?;
        write(&workspace, "board.toml", PATCH)?;
        let layers = WorkflowLayers::new()
            .with_global(&global)
            .with_workspace(&workspace);
        let gate = TrustGate::new(root.path(), &store.path().join("trust.toml"))?;

        // The workspace patch is a checkout document; it is refused until the
        // gate has accepted it, and the base is the operator's so it is not.
        let refused = load(&layers, &gate, "board")
            .err()
            .ok_or("the patch is refused")?;
        assert!(
            refused
                .to_string()
                .contains("replen trust accept workflow:board"),
            "{refused}"
        );
        let artifact = layers
            .candidates("board")?
            .into_iter()
            .find(|source| source.layer == WorkflowLayer::Workspace)
            .ok_or("the workspace patch")?
            .artifact(&gate)?
            .ok_or("the patch is a checkout artifact")?;
        let mut gate = gate;
        gate.accept(&artifact, "t1")?;

        let loaded = load(&layers, &gate, "board")?;
        let review = NodeId::parse("in-review")?;
        assert!(loaded.node(&review).is_none());
        let review = NodeId::parse("review")?;
        let explanation = loaded.node(&review).ok_or("the patched node")?;
        assert_eq!(explanation.layer, WorkflowLayer::Workspace);
        assert_eq!(
            explanation.actions.len(),
            1,
            "the patch replaces the node whole"
        );
        assert_eq!(
            loaded.action_layers.get(&(review.clone(), 0)),
            Some(&WorkflowLayer::Workspace),
            "the same node in two layers carries the winner's layer"
        );
        let run = NodeId::parse("run")?;
        assert_eq!(
            loaded.node(&run).ok_or("run")?.layer,
            WorkflowLayer::Global,
            "an inherited node carries the base's layer"
        );
        assert_eq!(
            loaded.action_layers.get(&(run, 0)),
            Some(&WorkflowLayer::Global)
        );
        Ok(())
    }

    #[test]
    fn the_rendered_explanation_names_a_layer_per_action() -> TestResult {
        let root = temp("workflow-explain-render");
        let store = temp("workflow-explain-render-store");
        let global = root.join("global");
        let workspace = root.join("workspace");
        write(&global, "board.toml", BOARD)?;
        write(&workspace, "board.toml", PATCH)?;
        let layers = WorkflowLayers::new()
            .with_global(&global)
            .with_workspace(&workspace);
        let mut gate = TrustGate::new(root.path(), &store.path().join("trust.toml"))?;
        let artifact = layers
            .candidates("board")?
            .into_iter()
            .find(|source| source.layer == WorkflowLayer::Workspace)
            .ok_or("the workspace patch")?
            .artifact(&gate)?
            .ok_or("the patch is a checkout artifact")?;
        gate.accept(&artifact, "t1")?;
        let loaded = load(&layers, &gate, "board")?;
        let review = NodeId::parse("review")?;
        let explanation = loaded.node(&review).ok_or("the patched node")?;
        let rendered = render(&loaded, &explanation, &loaded.edges(&review));
        assert!(
            rendered.contains("node review (gate, layer workspace)"),
            "{rendered}"
        );
        assert!(rendered.contains("layer workspace"), "{rendered}");
        assert!(
            rendered.contains("scripts/gates/offline.sh"),
            "the action text is on the same line: {rendered}"
        );
        assert!(rendered.contains("pin "), "{rendered}");

        let run = NodeId::parse("run")?;
        let explanation = loaded.node(&run).ok_or("run")?;
        let rendered = render(&loaded, &explanation, &loaded.edges(&run));
        assert!(rendered.contains("layer global"), "{rendered}");
        assert!(!rendered.contains("layer workspace"), "{rendered}");
        Ok(())
    }

    #[test]
    fn explain_needs_a_node_and_a_known_verb() {
        assert!(parse(["explain"]).is_err());
        assert!(parse(["delete", "x"]).is_err());
        assert_eq!(
            parse(["explain", "review", "--workflow", "board"])
                .map(|invocation| invocation.command),
            Ok(Command::Explain {
                node: "review".to_owned()
            })
        );
    }
}
