//! Databricks Workflows parser plugin — full-parse mode.
//!
//! Handles Databricks job definition files (YAML and JSON).
//! Detects by content heuristic: YAML/JSON with `tasks:` + `task_key:` or
//! `notebook_task:`/`spark_jar_task:` patterns typical of Databricks job specs.
//!
//! No tree-sitter grammar exists for Databricks YAML; this plugin parses
//! the YAML/JSON structure directly using serde_yaml/serde_json.
//!
//! Semantic node types produced:
//!
//!   job        — root node (label = job name)
//!   task       — each item in `tasks` (label = task_key + task type)
//!   cluster    — each item in `job_clusters` (label = cluster key)
//!   parameter  — each item in `parameters` (label = name : default)
//!   library    — each library entry within a task

mod configuration;
mod json_spans;
mod source_spans;

#[cfg(test)]
mod tests_configuration;

use intentumdiff_plugin_sdk::tree::{SemanticNode, SemanticNodeBuilder};
use serde_json::Value;

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct DatabricksParser;

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

const TASK_TYPE_KEYS: &[&str] = &[
    "notebook_task",
    "spark_jar_task",
    "spark_python_task",
    "spark_submit_task",
    "pipeline_task",
    "python_wheel_task",
    "sql_task",
    "dbt_task",
    "run_job_task",
    "condition_task",
    "for_each_task",
    "webhook_notifications",
];

fn is_databricks_yaml(content: &str) -> bool {
    (content.contains("tasks:") || content.contains("\"tasks\""))
        && TASK_TYPE_KEYS
            .iter()
            .any(|k| content.contains(k) || content.contains(&format!("\"{}\"", k)))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn leaf(id: &str, node_type: &str, label: &str) -> SemanticNode {
    SemanticNodeBuilder::new(id, node_type, label, 0, 0, 0, 0, String::new()).build()
}

fn parent_node(
    id: &str,
    node_type: &str,
    label: &str,
    children: Vec<SemanticNode>,
) -> SemanticNode {
    SemanticNodeBuilder::new(id, node_type, label, 0, 0, 0, 0, String::new())
        .children(children)
        .build()
}

fn str_val(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn task_type(task_map: &serde_json::Map<String, Value>) -> &'static str {
    for &key in TASK_TYPE_KEYS {
        if task_map.contains_key(key) {
            return key;
        }
    }
    "unknown_task"
}

fn parse_task(id: &str, task: &Value) -> Option<SemanticNode> {
    let map = task.as_object()?;
    let key = map
        .get("task_key")
        .map(str_val)
        .unwrap_or_else(|| "unknown".to_string());
    let kind = task_type(map);
    let label = format!("{} ({})", key, kind);
    let mut children = Vec::new();

    // Libraries
    if let Some(Value::Array(libs)) = map.get("libraries") {
        for (i, lib) in libs.iter().enumerate() {
            let lib_label = if let Some(m) = lib.as_object() {
                m.iter()
                    .next()
                    .map(|(k, v)| format!("{}: {}", k, str_val(v)))
                    .unwrap_or_else(|| "library".to_string())
            } else {
                str_val(lib)
            };
            children.push(leaf(&format!("{}.lib.{}", id, i), "library", &lib_label));
        }
    }

    // Dependencies
    if let Some(Value::Array(deps)) = map.get("depends_on") {
        for (i, dep) in deps.iter().enumerate() {
            let dep_label = dep
                .as_object()
                .and_then(|m| m.get("task_key"))
                .map(str_val)
                .unwrap_or_else(|| str_val(dep));
            if !dep_label.is_empty() {
                children.push(leaf(&format!("{}.dep.{}", id, i), "depends_on", &dep_label));
            }
        }
    }

    Some(parent_node(id, "task", &label, children))
}

fn parse_cluster(id: &str, cluster: &Value) -> Option<SemanticNode> {
    let map = cluster.as_object()?;
    let key = map
        .get("job_cluster_key")
        .or_else(|| map.get("cluster_key"))
        .or_else(|| map.get("cluster_name"))
        .map(str_val)
        .unwrap_or_else(|| "cluster".to_string());
    let node_type_id = map
        .get("new_cluster")
        .and_then(|c| c.get("node_type_id"))
        .map(str_val)
        .unwrap_or_default();
    let label = if node_type_id.is_empty() {
        key
    } else {
        format!("{} ({})", key, node_type_id)
    };
    Some(leaf(id, "cluster", &label))
}

fn parse_parameter(id: &str, param: &Value) -> Option<SemanticNode> {
    let map = param.as_object()?;
    let name = map.get("name").map(str_val).unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    let default = map.get("default").map(str_val).unwrap_or_default();
    let label = if default.is_empty() {
        name
    } else {
        format!("{} : {}", name, default)
    };
    Some(leaf(id, "parameter", &label))
}

fn parse_job(val: &Value, source: &str, is_json: bool) -> String {
    let root_map = match val.as_object() {
        Some(m) => m,
        None => return r#"{"error":"Not a JSON/YAML object"}"#.to_string(),
    };

    let job_name = root_map
        .get("name")
        .map(str_val)
        .unwrap_or_else(|| "job".to_string());
    let mut children: Vec<SemanticNode> = Vec::new();

    // Tasks
    if let Some(Value::Array(tasks)) = root_map.get("tasks") {
        for (i, task) in tasks.iter().enumerate() {
            if let Some(node) = parse_task(&format!("0.task.{}", i), task) {
                children.push(node);
            }
        }
    }

    // Job clusters
    if let Some(Value::Array(clusters)) = root_map.get("job_clusters") {
        for (i, cluster) in clusters.iter().enumerate() {
            if let Some(node) = parse_cluster(&format!("0.cluster.{}", i), cluster) {
                children.push(node);
            }
        }
    }

    // Parameters
    if let Some(Value::Array(params)) = root_map.get("parameters") {
        for (i, param) in params.iter().enumerate() {
            if let Some(node) = parse_parameter(&format!("0.param.{}", i), param) {
                children.push(node);
            }
        }
    }

    let mut root = parent_node("0", "job", &job_name, children);
    let mut spans = match source_spans::SourceSpans::new(source, is_json) {
        Ok(spans) => spans,
        Err(error) => return serde_json::json!({"error": error}).to_string(),
    };
    if let Err(error) = spans
        .attach(&mut root)
        .and_then(|()| configuration::append(&mut root, val, source, &mut spans))
    {
        return serde_json::json!({"error": error}).to_string();
    }
    match serde_json::to_string(&root) {
        Ok(s) => s,
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

fn process_impl(source: &str) -> String {
    // Empty or whitespace-only input is an empty job, not a parse error: the SDK conformance
    // suite requires a real tree here.
    if source.trim().is_empty() {
        return serde_json::to_string(&leaf("0", "job", "job"))
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string());
    }
    // Try YAML first (superset of JSON); fall back to serde_json for pure JSON
    let (val, is_json) = if let Ok(v) = serde_yaml::from_str::<Value>(source) {
        (v, false)
    } else if let Ok(v) = serde_json::from_str::<Value>(source) {
        (v, true)
    } else {
        return r#"{"error":"Failed to parse as YAML or JSON"}"#.to_string();
    };
    parse_job(&val, source, is_json)
}

impl Guest for DatabricksParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "databricks-workflow".to_string()
    }
    fn detect_language(filename: String, content: String) -> String {
        let lower = filename.to_lowercase();
        let is_yaml = lower.ends_with(".yml") || lower.ends_with(".yaml");
        let is_json = lower.ends_with(".json");
        if (is_yaml || is_json) && is_databricks_yaml(&content) {
            return "databricks-workflow".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        vec![]
    }
    fn language_ids() -> Vec<String> {
        vec!["databricks-workflow".to_string(), "databricks".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }

    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "name: etl_job\ntasks:\n  - task_key: ingest\n    notebook_task:\n      notebook_path: /notebooks/ingest\n".to_string(),
            new: "name: etl_job\nparameters:\n  - name: env\n    default: prod\ntasks:\n  - task_key: ingest\n    notebook_task:\n      notebook_path: /notebooks/ingest\n  - task_key: transform\n    depends_on:\n      - task_key: ingest\n    notebook_task:\n      notebook_path: /notebooks/transform\n".to_string(),
        }
    }
}
export!(DatabricksParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        DatabricksParser::process(source.to_string(), "databricks-workflow".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        DatabricksParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("job.yml", "resources:\n  jobs:\n    nightly:\n      tasks:\n        - task_key: ingest\n          notebook_task:\n            notebook_path: /etl/ingest\n", "databricks-workflow"),
            ("job.yaml", "resources:\n  jobs:\n    nightly:\n      tasks:\n        - task_key: ingest\n          notebook_task:\n            notebook_path: /etl/ingest\n", "databricks-workflow"),
            ("job.json", "{\"tasks\": [{\"notebook_task\": {}}]}", "databricks-workflow"),
            ("job.yml", "name: x\n", ""),
            ("notes.txt", "resources:\n  jobs:\n    nightly:\n      tasks:\n        - task_key: ingest\n          notebook_task:\n            notebook_path: /etl/ingest\n", ""),
        ],
        grammar_id: "databricks-workflow",
        language_ids: ["databricks-workflow", "databricks"],
        samples: [
            &DatabricksParser::example("databricks-workflow".to_string()).old,
            &DatabricksParser::example("databricks-workflow".to_string()).new,
        ],
        exported_grammar_id: DatabricksParser::grammar_id,
        exported_language_ids: DatabricksParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    fn assert_raw_source_ranges(node: &Value, source: &str) {
        let lines: Vec<_> = source.split('\n').collect();
        let position = &node["position"];
        let endpoint = |line: &str, col: &str| {
            let row = position[line].as_u64().expect("integer source row") as usize;
            let byte = position[col].as_u64().expect("integer byte column") as usize;
            let text = lines
                .get(row)
                .unwrap_or_else(|| panic!("{node}: row {row} outside source"));
            assert!(
                byte <= text.len(),
                "{node}: column {byte} outside row {row}"
            );
            assert!(
                text.is_char_boundary(byte),
                "{node}: column {byte} splits UTF-8"
            );
            (row, byte)
        };
        assert!(endpoint("start_line", "start_col") <= endpoint("end_line", "end_col"));
        for child in node["children"].as_array().unwrap() {
            assert_raw_source_ranges(child, source);
        }
    }

    #[test]
    fn yaml_root_ends_at_exact_eof_with_lf_and_crlf_variants() {
        for (source, end_line, end_col) in [
            ("name: job\ntasks: []", 1, 9),
            ("name: job\ntasks: []\n", 2, 0),
            ("name: job\r\ntasks: []", 1, 9),
            ("name: job\r\ntasks: []\r\n", 2, 0),
            ("name: café\ntasks: [] # 雪🚀", 1, 19),
        ] {
            let output = process_impl(source);
            assert_eq!(output, process_impl(source));
            let tree: Value = serde_json::from_str(&output).unwrap();
            assert!(tree.get("error").is_none(), "{tree}");
            assert_eq!(tree["position"]["end_line"], end_line, "{source:?}");
            assert_eq!(tree["position"]["end_col"], end_col, "{source:?}");
            assert_raw_source_ranges(&tree, source);
        }
    }

    #[test]
    fn partial_notebook_task_keeps_ranges_inside_original_source() {
        for source in [
            "name: x\ntasks:\n  - task_key: a\n    notebook_task:",
            "tasks:\n  - task_key: ingest\n    notebook_task:",
            "tasks:\n  - task_key: ingest\n    notebook_task:\n",
            "tasks:\r\n  - task_key: ingest\r\n    notebook_task:",
        ] {
            let tree: Value = serde_json::from_str(&process_impl(source)).unwrap();
            assert!(tree.get("error").is_none(), "{tree}");
            assert_eq!(tree["children"][0]["id"], "0.task.0");
            assert_eq!(
                tree["children"][0]["position"]["start_line"],
                if source.starts_with("name:") { 2 } else { 1 }
            );
            assert_eq!(tree["children"][0]["position"]["start_col"], 4);
            assert_raw_source_ranges(&tree, source);
        }
        let incomplete: Value =
            serde_json::from_str(&process_impl("tasks:\n  - task_key: \"")).unwrap();
        assert!(incomplete["error"].is_string());
    }

    #[test]
    fn multiblock_workflow_keeps_indexed_ids_and_distinct_ranges_at_eof() {
        let yaml = "name: café\ntasks:\n  - task_key: same\n    notebook_task: {notebook_path: /one}\n    libraries:\n      - pypi: {package: é}\n  - task_key: same\n    notebook_task: {notebook_path: /two}\n    depends_on:\n      - task_key: same\njob_clusters:\n  - job_cluster_key: shared\n    new_cluster: {node_type_id: i3.xlarge}\nparameters:\n  - name: env\n    default: 雪🚀";
        for source in [
            yaml.to_string(),
            format!("{yaml}\n"),
            yaml.replace('\n', "\r\n"),
        ] {
            let output = process_impl(&source);
            assert_eq!(output, process_impl(&source));
            let tree: Value = serde_json::from_str(&output).unwrap();
            assert!(tree.get("error").is_none(), "{tree}");
            let nodes = tree["children"].as_array().unwrap();
            let domain: Vec<_> = nodes
                .iter()
                .filter(|node| {
                    matches!(
                        node["node_type"].as_str(),
                        Some("task" | "cluster" | "parameter")
                    )
                })
                .collect();
            assert_eq!(domain.len(), 4);
            let find = |id: &str, kind: &str| {
                let node = domain
                    .iter()
                    .copied()
                    .find(|node| node["id"] == id)
                    .unwrap();
                assert_eq!(node["node_type"], kind);
                node
            };
            let task0 = find("0.task.0", "task");
            let task1 = find("0.task.1", "task");
            let library = task0["children"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["id"] == "0.task.0.lib.0")
                .unwrap();
            let dependency = task1["children"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["id"] == "0.task.1.dep.0")
                .unwrap();
            for (node, id, row) in [
                (task0, "0.task.0", 2),
                (library, "0.task.0.lib.0", 5),
                (task1, "0.task.1", 6),
                (dependency, "0.task.1.dep.0", 9),
                (find("0.cluster.0", "cluster"), "0.cluster.0", 11),
                (find("0.param.0", "parameter"), "0.param.0", 14),
            ] {
                assert_eq!(node["id"], id);
                assert_eq!(node["position"]["start_line"], row);
                assert_eq!(
                    node["position"]["start_col"],
                    if row == 5 || row == 9 { 8 } else { 4 }
                );
            }
            assert_ne!(task0["position"], task1["position"]);
            let configuration: Vec<_> =
                nodes.iter().filter(|node| !domain.contains(node)).collect();
            assert_eq!(configuration.len(), 4);
            for (node, kind, label) in configuration
                .into_iter()
                .zip([
                    ("array_field", "tasks"),
                    ("array_field", "job_clusters"),
                    ("array_field", "parameters"),
                    ("string_field", "name"),
                ])
                .map(|(node, (kind, label))| (node, kind, label))
            {
                assert_eq!(node["node_type"], kind);
                assert_eq!(node["label"], label);
                let p = &node["position"];
                assert_eq!(p["start_line"], p["end_line"]);
                let line = source
                    .split('\n')
                    .nth(p["start_line"].as_u64().unwrap() as usize)
                    .unwrap();
                assert_eq!(
                    &line[p["start_col"].as_u64().unwrap() as usize
                        ..p["end_col"].as_u64().unwrap() as usize],
                    label
                );
            }
            fn unique(node: &Value, seen: &mut std::collections::HashSet<String>) {
                assert!(
                    seen.insert(node["id"].as_str().unwrap().to_owned()),
                    "duplicate {}",
                    node["id"]
                );
                for child in node["children"].as_array().unwrap() {
                    unique(child, seen);
                }
            }
            unique(&tree, &mut std::collections::HashSet::new());
            assert_raw_source_ranges(&tree, &source);
        }
    }

    #[test]
    fn large_workflows_keep_last_task_byte_ranges() {
        for count in [500, 2000] {
            let yaml = format!(
                "name: café\ntasks:\n{}",
                "  - task_key: same\n    notebook_task: {notebook_path: /x}\n".repeat(count)
            );
            let json = format!(
                r#"{{"name":"café","tasks":[{}]}}"#,
                vec![r#"{"task_key":"same","notebook_task":{}}"#; count].join(",")
            );
            for source in [yaml, json] {
                let start = std::time::Instant::now();
                let output = process_impl(&source);
                eprintln!(
                    "span-scaling count={count} multiline={} elapsed={:?}",
                    source.contains('\n'),
                    start.elapsed()
                );
                let tree: Value = serde_json::from_str(&output).unwrap();
                assert!(tree.get("error").is_none(), "{tree}");
                let nodes: Vec<_> = tree["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|node| node["node_type"] == "task")
                    .collect();
                assert_eq!(nodes.len(), count);
                if source.contains('\n') {
                    assert_eq!(nodes[count - 1]["position"]["start_line"], count * 2);
                    assert_eq!(nodes[count - 1]["position"]["start_col"], 4);
                } else {
                    assert_eq!(
                        nodes[count - 1]["position"]["start_col"],
                        source.rfind("{\"task_key").unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn json_surrogate_pairs_keep_semantics_and_original_byte_ranges() {
        let source =
            r#"{"name":"\uD83D\uDE80","tasks":[{"task_key":"launch","notebook_task":{}}]}"#;
        let tree: Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        assert_eq!(tree["label"], "🚀");
        assert_eq!(tree["children"][0]["position"]["start_line"], 0);
        assert_eq!(tree["children"][0]["position"]["start_col"], 32);
        assert_eq!(tree["children"][0]["position"]["end_col"], 72);
    }

    #[test]
    fn workflow_nodes_retain_distinct_yaml_and_json_source_ranges() {
        let source = "name: café\nparameters:\n  - name: env\n    default: prod\ntasks:\n  - task_key: same\n    notebook_task: {notebook_path: /one}\n  - task_key: same\n    notebook_task: {notebook_path: /two}\n    depends_on:\n      - task_key: same\n";
        let tree: Value = serde_json::from_str(&process_impl(source)).unwrap();
        let nodes = tree["children"].as_array().unwrap();
        assert_eq!(nodes[0]["position"]["start_line"], 5);
        assert_eq!(nodes[0]["position"]["start_col"], 4);
        assert_eq!(nodes[1]["position"]["start_line"], 7);
        assert_eq!(nodes[2]["position"]["start_line"], 2);
        assert_eq!(nodes[1]["children"][0]["position"]["start_line"], 10);
        let json = "{\"name\":\"café\",\"tasks\":[{\"task_key\":\"same\",\"notebook_task\":{}}]}";
        let tree: Value = serde_json::from_str(&process_impl(json)).unwrap();
        assert_eq!(
            tree["children"][0]["position"]["start_col"],
            json.find("{\"task_key").unwrap()
        );
    }

    #[test]
    fn grammar_id_nonempty() {
        assert!(!DatabricksParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = DatabricksParser::grammar_id();
        let ids = DatabricksParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        // Databricks detection requires YAML content with tasks and a task type key.
        let content = "tasks:\n- notebook_task:\n    notebook_path: /path";
        let r = DatabricksParser::detect_language("job.yml".to_string(), content.to_string());
        assert_eq!(r.as_str(), "databricks-workflow");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r = DatabricksParser::detect_language(
            "test.xyz_notareal_ext_9z8y".to_string(),
            "".to_string(),
        );
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }
}
