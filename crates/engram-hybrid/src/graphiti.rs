//! The Graphiti add-on's recall leg: Graphiti's own ranking, read from the Python
//! script `memory_graph_recall.py`, run under the add-on's venv.
//!
//! Compiled only with the `graphiti` feature. Full recall in this mode never opens a
//! [`engram_graph::GraphClient`]: the Python child is the whole leg, so the facts,
//! their order and the neighbours are Graphiti's, untouched by fusion.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use engram_config::Config;
use engram_graph::{GraphAddon, check_contract};
use engram_tenant::GraphScope;

use crate::{GRAPHITI_LEG_OK as LEG_OK, GraphLeg};

/// Where the leg's interpreter and script are. Passed in (through
/// [`crate::RecallEnv`]) so a test points them into a temp directory.
#[derive(Clone, Debug)]
pub(crate) struct GraphitiPaths {
    /// The add-on venv's interpreter. Never a bare `python3`.
    pub python: PathBuf,
    pub script: PathBuf,
}

impl GraphitiPaths {
    /// `ENGRAM_GRAPH_PYTHON` or `<graph dir>/venv/bin/python`, and
    /// `<graph dir>/memory_graph_recall.py`. Reads the process environment.
    pub(crate) fn resolve() -> Self {
        Self {
            python: engram_paths::graph_python(),
            script: engram_paths::graph_dir().join("memory_graph_recall.py"),
        }
    }
}

/// How long the child gets before it is killed.
///
/// This bounds the CHILD so a stalled Neo4j cannot hang the process forever; it is
/// not the per-prompt budget (the recall hook layers its much shorter
/// `recall.inject.timeout_ms` on top). The floor keeps a misconfigured 0 from meaning
/// "never run".
fn budget(config: &Config) -> Duration {
    Duration::from_millis(config.recall.timeout_ms.max(250))
}

fn fail(legs: &mut HashMap<String, String>, message: String) -> GraphLeg {
    legs.insert("graph".into(), message);
    GraphLeg::empty()
}

/// Run `memory_graph_recall.py` for `query` in the tenant's group and parse its reply.
///
/// On success `legs["graph"]` is [`LEG_OK`]; on any failure it holds the reason and
/// the returned leg is empty. There is no degrade: a Graphiti selection that cannot
/// answer is the caller's error, because silently substituting another ordering is
/// the one thing this mode exists to prevent.
pub(crate) async fn recall_leg(
    config: &Config,
    config_path: &Path,
    scope: &GraphScope,
    paths: &GraphitiPaths,
    query: &str,
    k: usize,
    legs: &mut HashMap<String, String>,
) -> GraphLeg {
    // No `python3` fallback: the add-on's packages live in its venv and nowhere else,
    // and a bare interpreter would fail on `import graphiti_core` with a worse message.
    if !paths.python.is_file() {
        return fail(
            legs,
            format!(
                "graphiti: the add-on venv is missing ({}); run install.sh",
                paths.python.display()
            ),
        );
    }
    // tokio::process + a deadline: a stalled Neo4j must not block a worker or the
    // prompt hook.
    let mut command = tokio::process::Command::new(&paths.python);
    command
        .arg(&paths.script)
        .arg(query)
        .arg("--k")
        .arg(k.to_string());
    // `--group` only for a named tenant. A script that predates the flag does not
    // ignore it: its hand-rolled parser folds the flag's VALUE into the query text.
    // The legacy group is the script's own default, so omitting it changes nothing; a
    // named tenant sends it, and the echo check below refuses a script that ignored it.
    if is_named_tenant(scope) {
        command.arg("--group").arg(scope.tenant());
    }
    let spawned = command
        .arg("--json")
        .arg("--json-full")
        // The script resolves the same engram.yaml this process loaded.
        .env("ENGRAM_CONFIG", config_path)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(budget(config), spawned).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return fail(
                legs,
                format!(
                    "graphiti: could not run {} {}: {error}",
                    paths.python.display(),
                    paths.script.display()
                ),
            );
        }
        // kill_on_drop reaps the child as the future is dropped here.
        Err(_) => {
            return fail(
                legs,
                format!("graphiti: timed out after {}ms", budget(config).as_millis()),
            );
        }
    };
    if !output.status.success() {
        // stderr used to be discarded, so every failure looked the same.
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim().lines().last().unwrap_or("no output");
        return fail(
            legs,
            format!("graphiti: exited {}: {detail}", output.status),
        );
    }
    let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return fail(legs, "graphiti: invalid response".into());
    };
    // The reply must name this engram's contract version. A bare array (the shape of a
    // script older than the contract) or an object without the field is refused, not
    // parsed on a best-effort basis: a script and a binary that disagree about the
    // shape must be re-installed together.
    if let Err(error) = check_contract(GraphAddon::Graphiti, &reply) {
        return fail(legs, format!("graphiti: {error}"));
    }
    // Make the script PROVE it honoured the scope. `--group` is silently ignored by a
    // script that predates it, so its presence on the command line guarantees nothing;
    // a current script echoes the group it actually filtered on. A missing or wrong
    // echo for a named tenant may mean another identity's records, which is strictly
    // worse than none. The legacy tenant is exempt: it has no boundary to cross.
    if is_named_tenant(scope) {
        let echoed = reply.get("group").and_then(serde_json::Value::as_str);
        if echoed != Some(scope.tenant()) {
            return fail(
                legs,
                format!(
                    "graphiti: did not confirm tenant scoping (asked for {:?}, reply said \
                     {:?}); the installed {} is too old to partition by group, re-run install.sh",
                    scope.tenant(),
                    echoed.unwrap_or("nothing"),
                    paths.script.display(),
                ),
            );
        }
    }
    let mut leg = GraphLeg::empty();
    leg.neighbours = reply
        .get("neighbours")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let records = reply
        .get("records")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for row in records {
        let Some(file) = row.get("file").and_then(serde_json::Value::as_str) else {
            continue;
        };
        leg.files.push(file.to_string());
        let facts = row
            .get("facts")
            .and_then(serde_json::Value::as_array)
            .map(|facts| {
                facts
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        leg.facts_by_file.insert(file.to_string(), facts);
    }
    legs.insert("graph".into(), LEG_OK.into());
    leg
}

fn is_named_tenant(scope: &GraphScope) -> bool {
    !scope.tenant().is_empty() && scope.tenant() != engram_tenant::LEGACY_GRAPH_GROUP
}

/// A fixture add-on for tests (here and in `lib.rs`): a stand-in for the Graphiti
/// `<graph dir>`, so the leg runs through the argv it uses for real.
#[cfg(test)]
pub(crate) mod fake {
    use super::GraphitiPaths;
    use std::path::PathBuf;

    /// A fixture `<graph dir>` standing in for the add-on: `memory_graph_recall.py`
    /// is the given script, and `venv/bin/python` is a symlink to the box's `python3`,
    /// so the leg is driven through the same argv it uses for real.
    pub(crate) struct FakeGraphiti {
        pub(crate) dir: PathBuf,
        pub(crate) paths: GraphitiPaths,
    }

    impl FakeGraphiti {
        pub(crate) fn new(name: &str, script: &str) -> Self {
            let dir = Self::dir(name);
            std::fs::create_dir_all(dir.join("venv/bin")).unwrap();
            // A symlink to the `python3` on PATH, not a `#!/bin/sh` shim: a shim is
            // written and then executed, and a test on another thread that forks in
            // between briefly holds the write fd, so the exec fails with ETXTBSY
            // ("Text file busy"). A symlink is never open for writing.
            let python = dir.join("venv/bin/python");
            std::os::unix::fs::symlink(Self::python3_on_path(), &python).unwrap();
            let script_path = dir.join("memory_graph_recall.py");
            std::fs::write(&script_path, script).unwrap();
            Self {
                dir,
                paths: GraphitiPaths {
                    python,
                    script: script_path,
                },
            }
        }

        /// The first `python3` on PATH (what the shim used to `exec`).
        fn python3_on_path() -> PathBuf {
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths)
                .map(|dir| dir.join("python3"))
                .find(|candidate| candidate.is_file())
                .expect("python3 on PATH")
        }

        /// The script exists but there is no venv.
        pub(crate) fn without_venv(name: &str, script: &str) -> Self {
            let fake = Self::new(name, script);
            std::fs::remove_dir_all(fake.dir.join("venv")).unwrap();
            fake
        }

        pub(crate) fn dir(name: &str) -> PathBuf {
            std::env::temp_dir().join(format!(
                "engram-hybrid-graphiti-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ))
        }
    }

    impl Drop for FakeGraphiti {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// Print `reply` (a Python literal) with the contract field.
    pub(crate) fn replying(literal: &str) -> String {
        format!("import json\nprint(json.dumps({literal}))\n")
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeGraphiti, replying};
    use super::*;
    use engram_tenant::Tenant;

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn legacy_scope() -> GraphScope {
        Tenant::resolve(&config("backend: ollama\n"), None)
            .unwrap()
            .graph_scope("-test")
            .unwrap()
    }

    fn named_scope(name: &str) -> GraphScope {
        let config = config(&format!(
            "tenants:\n  {name}:\n    slugs: ['-test']\n    vault: /vaults/{name}\n"
        ));
        Tenant::resolve(&config, Some(name))
            .unwrap()
            .graph_scope("-test")
            .unwrap()
    }

    async fn run(
        fake: &FakeGraphiti,
        config: &Config,
        scope: &GraphScope,
    ) -> (GraphLeg, HashMap<String, String>) {
        let mut legs = HashMap::new();
        let leg = recall_leg(
            config,
            Path::new("/tmp/engram-test.yaml"),
            scope,
            &fake.paths,
            "dns failover",
            4,
            &mut legs,
        )
        .await;
        (leg, legs)
    }

    /// A stalled Graphiti must not hold a prompt open: the child sleeps far longer
    /// than the budget; the leg comes back promptly, empty, and says why.
    #[tokio::test]
    async fn a_hung_child_is_killed_at_the_deadline() {
        let fake = FakeGraphiti::new("hang", "import time\ntime.sleep(30)\n");
        let started = std::time::Instant::now();
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 300}\n"),
            &legacy_scope(),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(leg.files.is_empty(), "a timed-out leg must yield nothing");
        assert!(
            elapsed < Duration::from_secs(5),
            "the deadline was not enforced: took {elapsed:?}"
        );
        assert!(legs["graph"].contains("timed out"), "{:?}", legs["graph"]);
    }

    /// A child that fails reports its last stderr line, not an opaque string.
    #[tokio::test]
    async fn a_failing_child_reports_why() {
        let fake = FakeGraphiti::new(
            "fail",
            "import sys\nsys.stderr.write('neo4j unreachable\\n')\nsys.exit(1)\n",
        );
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert!(leg.files.is_empty());
        assert!(
            legs["graph"].contains("neo4j unreachable"),
            "stderr was discarded: {:?}",
            legs["graph"]
        );
    }

    /// Per-record facts and Graphiti's own order survive the leg.
    #[tokio::test]
    async fn records_keep_their_own_facts_and_order() {
        let fake = FakeGraphiti::new(
            "ok",
            &replying(
                "{'contract': 1, 'group': 'canonical', 'neighbours': [], 'records': [\
                 {'file': 'b.md', 'facts': ['b uses y', 'b runs_on z']},\
                 {'file': 'a.md', 'facts': ['a owns x']}]}",
            ),
        );
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert_eq!(legs["graph"], LEG_OK);
        assert_eq!(
            leg.files,
            vec!["b.md", "a.md"],
            "Graphiti's order, untouched"
        );
        assert_eq!(leg.facts_by_file["a.md"], vec!["a owns x"]);
        assert_eq!(leg.facts_by_file["b.md"], vec!["b uses y", "b runs_on z"]);
    }

    /// An old script must not be able to silently defeat tenant scoping.
    #[tokio::test]
    async fn a_script_that_cannot_scope_by_tenant_is_refused() {
        let config = config("recall: {timeout_ms: 5000}\n");
        let scope = named_scope("work");

        // Records, the contract, no echo: the dangerous case.
        let old = FakeGraphiti::new(
            "no-group-echo",
            &replying("{'contract': 1, 'records': [{'file': 'secret.md', 'facts': ['x']}]}"),
        );
        let (leg, legs) = run(&old, &config, &scope).await;
        assert!(
            leg.files.is_empty(),
            "unverified records must not be returned"
        );
        assert!(
            legs["graph"].contains("did not confirm tenant scoping"),
            "{:?}",
            legs["graph"]
        );

        // The WRONG group echoed is refused the same way.
        let wrong = FakeGraphiti::new(
            "wrong-group-echo",
            &replying(
                "{'contract': 1, 'group': 'homelab', 'records': [{'file': 'a.md', 'facts': []}]}",
            ),
        );
        let (leg, legs) = run(&wrong, &config, &scope).await;
        assert!(leg.files.is_empty());
        assert!(
            legs["graph"].contains("did not confirm"),
            "{:?}",
            legs["graph"]
        );

        // The right echo passes.
        let good = FakeGraphiti::new(
            "right-group-echo",
            &replying(
                "{'contract': 1, 'group': 'work', 'records': [{'file': 'a.md', 'facts': ['f']}]}",
            ),
        );
        let (leg, legs) = run(&good, &config, &scope).await;
        assert_eq!(legs["graph"], LEG_OK);
        assert_eq!(leg.files, vec!["a.md"]);
    }

    /// The legacy tenant sends no `--group` (an old parser would eat its value into the
    /// query); a named tenant does. The fixture echoes its own argv.
    #[tokio::test]
    async fn the_legacy_tenant_sends_no_group_flag() {
        // The fixture records its argv in a side file, since the leg does not return it.
        let argv_file = std::env::temp_dir().join(format!(
            "engram-hybrid-argv-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let script = format!(
            "import json, sys\n\
             open({:?}, 'w').write('\\n'.join(sys.argv[1:]))\n\
             group = sys.argv[sys.argv.index('--group') + 1] if '--group' in sys.argv else 'canonical'\n\
             print(json.dumps({{'contract': 1, 'group': group, 'records': [], 'neighbours': []}}))\n",
            argv_file.display().to_string()
        );
        let fake = FakeGraphiti::new("argv", &script);
        let config = config("recall: {timeout_ms: 5000}\n");

        let (_, legs) = run(&fake, &config, &legacy_scope()).await;
        assert_eq!(legs["graph"], LEG_OK);
        let argv = std::fs::read_to_string(&argv_file).unwrap();
        let argv: Vec<&str> = argv.lines().collect();
        assert_eq!(
            argv,
            vec!["dns failover", "--k", "4", "--json", "--json-full"],
            "the legacy path sends no --group"
        );

        let (_, legs) = run(&fake, &config, &named_scope("work")).await;
        assert_eq!(legs["graph"], LEG_OK);
        let argv = std::fs::read_to_string(&argv_file).unwrap();
        let argv: Vec<&str> = argv.lines().collect();
        assert!(
            argv.windows(2).any(|pair| pair == ["--group", "work"]),
            "a named tenant must scope the child: {argv:?}"
        );
        std::fs::remove_file(&argv_file).ok();
    }

    /// The child is told which engram.yaml this process loaded.
    #[tokio::test]
    async fn the_child_gets_the_loaded_config_path() {
        let fake = FakeGraphiti::new(
            "env",
            &replying(
                "{'contract': 1, 'group': 'canonical', 'neighbours': [], 'records': [\
                 {'file': 'a.md', 'facts': [__import__('os').environ.get('ENGRAM_CONFIG', 'unset')]}]}",
            ),
        );
        let (leg, _) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert_eq!(leg.facts_by_file["a.md"], vec!["/tmp/engram-test.yaml"]);
    }

    /// Graphiti's 1-hop neighbours are part of its reply and pass through.
    #[tokio::test]
    async fn neighbours_survive() {
        let fake = FakeGraphiti::new(
            "neighbours",
            &replying(
                "{'contract': 1, 'group': 'canonical', 'records': [{'file': 'a.md', 'facts': ['f1']}],\
                 'neighbours': ['related-one', 'related-two']}",
            ),
        );
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert_eq!(legs["graph"], LEG_OK);
        assert_eq!(leg.neighbours, vec!["related-one", "related-two"]);
    }

    /// The contract is strict: the pre-contract bare array, an object without the
    /// field, and another version are all refused, even for the legacy tenant (v1.4.0
    /// accepted the bare array there).
    #[tokio::test]
    async fn a_reply_without_the_contract_is_refused() {
        let config = config("recall: {timeout_ms: 5000}\n");
        for (name, reply) in [
            ("bare-array", "[{'file': 'a.md', 'facts': ['f']}]"),
            (
                "no-contract",
                "{'group': 'canonical', 'records': [{'file': 'a.md', 'facts': ['f']}]}",
            ),
            (
                "other-contract",
                "{'contract': 2, 'group': 'canonical', 'records': [{'file': 'a.md', 'facts': ['f']}]}",
            ),
        ] {
            let fake = FakeGraphiti::new(name, &replying(reply));
            let (leg, legs) = run(&fake, &config, &legacy_scope()).await;
            assert!(leg.files.is_empty(), "{name}: {:?}", leg.files);
            assert!(
                legs["graph"]
                    .starts_with("graphiti: graph add-on 'graphiti' replied with contract"),
                "{name}: {:?}",
                legs["graph"]
            );
            assert!(legs["graph"].contains("re-run install.sh"), "{name}");
        }
    }

    /// With no add-on venv the leg fails closed and never falls back to `python3`:
    /// the stub script would drop a marker file if anything ran it.
    #[tokio::test]
    async fn a_missing_venv_fails_closed_and_never_runs_python3() {
        let dir = FakeGraphiti::dir("novenv");
        let marker = dir.join("ran");
        let fake = FakeGraphiti::without_venv(
            "novenv",
            &format!("open({:?}, 'w').write('x')\n", marker.display().to_string()),
        );
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert!(leg.files.is_empty());
        assert!(
            legs["graph"].starts_with("graphiti: the add-on venv is missing ("),
            "{:?}",
            legs["graph"]
        );
        assert!(
            legs["graph"].ends_with("); run install.sh"),
            "{:?}",
            legs["graph"]
        );
        assert!(
            !marker.exists(),
            "something ran the script without the venv"
        );
    }

    #[tokio::test]
    async fn garbage_output_is_an_invalid_response() {
        let fake = FakeGraphiti::new("garbage", "print('not json')\n");
        let (leg, legs) = run(
            &fake,
            &config("recall: {timeout_ms: 5000}\n"),
            &legacy_scope(),
        )
        .await;
        assert!(leg.files.is_empty());
        assert_eq!(legs["graph"], "graphiti: invalid response");
    }

    #[test]
    fn the_budget_comes_from_config_and_has_a_floor() {
        assert_eq!(
            budget(&config("recall: {timeout_ms: 1200}\n")),
            Duration::from_millis(1200)
        );
        assert_eq!(
            budget(&config("backend: ollama\n")),
            Duration::from_millis(15_000)
        );
        assert_eq!(
            budget(&config("recall: {timeout_ms: 0}\n")),
            Duration::from_millis(250)
        );
        // the prompt budget is the tighter of the two
        let c = config("backend: ollama\n");
        assert!(Duration::from_millis(c.recall.inject.timeout_ms) < budget(&c));
    }
}
