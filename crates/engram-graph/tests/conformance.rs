//! The graph conformance suite: one set of scenarios, run against every native
//! backend this build has.
//!
//! * `sqlite::*` runs every scenario on an in-memory SQLite graph, in every build.
//! * `neo4j::*` (feature `neo4j`) runs the same scenarios against a real Neo4j
//!   server named by `ENGRAM_TEST_NEO4J_HTTP` (`ENGRAM_TEST_NEO4J_USER`,
//!   `ENGRAM_TEST_NEO4J_PASSWORD`), as the `graphiti-live` CI job provides. With the
//!   variable unset each test prints `skip` and passes, so a plain `cargo test`
//!   needs no server. Each test writes under its own tenant (`conf-<test>-<pid>`)
//!   and deletes it before and after, so a server can be shared by concurrent runs;
//!   never point it at a graph that holds data you need.
//! * `neo4j::*_matches_sqlite` additionally writes one generated store to both and
//!   asserts every read answers the same.
//!
//! Graphiti is not a native backend (its recall is its own mode) and is tested by
//! its own suite. Two orders are not part of the contract and are compared as
//! sets: the facts inside one keyword or semantic hit (the order SQLite happens to
//! return rows in).

use engram_graph::sqlite::SqliteGraph;
use engram_graph::{
    EvidenceState, FileEvidence, GraphAddon, GraphBackend, GraphRead, GraphStats, GraphWrite,
    NativeTriple, Neighbor, RecallHit, WriterStatus,
};
use engram_tenant::GraphScope;

/// Everything a native backend implements.
trait Native: GraphRead + GraphWrite + WriterStatus {}
impl<T: GraphRead + GraphWrite + WriterStatus> Native for T {}

/// The scopes of one scenario: `slug(..)` under the scenario's tenant, and
/// `foreign(..)` under a second tenant that must never leak in.
#[derive(Clone)]
struct Scopes {
    tenant: String,
}

impl Scopes {
    fn new(tenant: &str) -> Self {
        Self {
            tenant: tenant.to_string(),
        }
    }
    fn main(&self) -> GraphScope {
        self.slug("s")
    }
    fn slug(&self, slug: &str) -> GraphScope {
        GraphScope::unchecked(self.tenant.clone(), slug)
    }
    fn foreign(&self, slug: &str) -> GraphScope {
        GraphScope::unchecked(format!("{}-u", self.tenant), slug)
    }
}

fn triple(subject: &str, relation: &str, object: &str) -> NativeTriple {
    NativeTriple {
        subject: subject.into(),
        relation: relation.into(),
        object: object.into(),
        confidence: 0.95,
        temporal: "current".into(),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

async fn memories(graph: &impl Native, scope: &GraphScope, files: &[(&str, i64)]) {
    for (file, mtime) in files {
        graph
            .upsert_memory(scope, file, file, "", "corpo", *mtime)
            .await
            .unwrap();
    }
}

/// Hits with the facts inside each one sorted (their order is not contractual).
fn canonical(mut hits: Vec<RecallHit>) -> Vec<(String, f64, Vec<String>)> {
    hits.iter_mut().for_each(|hit| hit.facts.sort());
    hits.into_iter()
        .map(|hit| (hit.file, hit.score, hit.facts))
        .collect()
}

// ---- scenarios -------------------------------------------------------------------

async fn a_token_matches_whole_words_only(graph: &impl Native, at: &Scopes) {
    // "esta" must not find "restarts": bare substring matching was the original bug.
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                triple("restarts", "uses", "systemd"),
                triple("esta", "uses", "tool"),
            ],
        )
        .await
        .unwrap();
    let facts = graph
        .facts_for_tokens(&s, &strings(&["esta"]), 10)
        .await
        .unwrap();
    assert_eq!(facts, vec!["esta uses tool"]);
}

async fn an_exact_match_outranks_a_partial_one_and_support_breaks_ties(
    graph: &impl Native,
    at: &Scopes,
) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                triple("pagcoin-gateway", "uses", "tailscale"),
                triple("gateway", "hosts", "lnd"),
                triple("lnd", "runs_on", "pagcoin-gateway"),
            ],
        )
        .await
        .unwrap();
    let facts = graph
        .facts_for_tokens(&s, &strings(&["gateway"]), 10)
        .await
        .unwrap();
    assert_eq!(
        facts,
        vec![
            "gateway hosts lnd",
            "lnd runs_on pagcoin-gateway",
            "pagcoin-gateway uses tailscale"
        ]
    );
    let facts = graph
        .facts_for_tokens(&s, &strings(&["lnd", "gateway"]), 10)
        .await
        .unwrap();
    assert_eq!(facts[0], "gateway hosts lnd");
    // A token listed twice counts twice, as SQLite runs its statements per token.
    let twice = graph
        .facts_for_tokens(&s, &strings(&["lnd", "lnd", "gateway"]), 10)
        .await
        .unwrap();
    assert_eq!(twice[0], "gateway hosts lnd");
    assert_eq!(twice.len(), 3);
}

async fn at_most_three_triple_facts_per_token_and_the_limit_applies(
    graph: &impl Native,
    at: &Scopes,
) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    let many: Vec<NativeTriple> = (0..6)
        .map(|n| triple("hub", "uses", &format!("servico{n}")))
        .collect();
    graph.replace_triples(&s, "a.md", &many).await.unwrap();
    assert_eq!(
        graph
            .facts_for_tokens(&s, &strings(&["hub"]), 10)
            .await
            .unwrap(),
        vec![
            "hub uses servico0",
            "hub uses servico1",
            "hub uses servico2"
        ]
    );
    assert_eq!(
        graph
            .facts_for_tokens(&s, &strings(&["HUB"]), 2)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(graph.facts_for_tokens(&s, &[], 5).await.unwrap().is_empty());
}

async fn closed_quarantined_and_other_scopes_never_surface(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                NativeTriple {
                    temporal: "formerly".into(),
                    ..triple("antigo", "uses", "coisa")
                },
                NativeTriple {
                    confidence: 0.1,
                    ..triple("duvidoso", "uses", "coisa")
                },
                triple("vivo", "uses", "coisa"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        graph
            .facts_for_tokens(&s, &strings(&["coisa"]), 10)
            .await
            .unwrap(),
        vec!["vivo uses coisa"]
    );
    for other in [at.slug("outro"), at.foreign("s")] {
        assert!(
            graph
                .facts_for_tokens(&other, &strings(&["vivo"]), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .keyword_files(&other, &strings(&["vivo"]), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

async fn keyword_files_score_text_facts_and_triples(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    graph
        .upsert_memory(&s, "a.md", "gateway dns", "resolver", "unbound local", 1)
        .await
        .unwrap();
    graph
        .upsert_memory(&s, "b.md", "outra", "nota", "nada relevante", 1)
        .await
        .unwrap();
    graph
        .replace_facts(&s, "a.md", &strings(&["o resolver usa unbound"]))
        .await
        .unwrap();
    graph
        .replace_triples(&s, "a.md", &[triple("unbound", "runs_on", "gateway")])
        .await
        .unwrap();
    graph
        .replace_facts(&s, "b.md", &strings(&["fato sem relacao"]))
        .await
        .unwrap();
    let hits = graph
        .keyword_files(&s, &strings(&["unbound"]), 5)
        .await
        .unwrap();
    // memory text + fact + triple.
    assert_eq!(
        canonical(hits),
        vec![(
            "a.md".to_string(),
            3.0,
            strings(&["o resolver usa unbound", "unbound runs_on gateway"])
        )]
    );
    // Two tokens: one point per token in the memory's own text, one per matching
    // fact or triple row; the tie between files breaks by name.
    let hits = graph
        .keyword_files(&s, &strings(&["nota", "unbound"]), 5)
        .await
        .unwrap();
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.file.as_str(), hit.score))
            .collect::<Vec<_>>(),
        vec![("a.md", 3.0), ("b.md", 1.0)]
    );
    assert_eq!(
        graph
            .keyword_files(&s, &strings(&["nota", "unbound"]), 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(graph.keyword_files(&s, &[], 5).await.unwrap().is_empty());
}

async fn semantic_files_rank_by_best_fact_per_memory(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(
        graph,
        &s,
        &[("perto.md", 1), ("longe.md", 1), ("oposto.md", 1)],
    )
    .await;
    graph
        .replace_facts(&s, "perto.md", &strings(&["fato perto", "fato quase"]))
        .await
        .unwrap();
    graph
        .replace_facts(&s, "longe.md", &strings(&["fato longe"]))
        .await
        .unwrap();
    graph
        .replace_facts(&s, "oposto.md", &strings(&["fato oposto", "sem vetor"]))
        .await
        .unwrap();
    graph
        .set_fact_embeddings(
            &s,
            "perto.md",
            &[
                ("fato perto", vec![1.0, 0.0]),
                ("fato quase", vec![0.7, 0.7]),
            ],
        )
        .await
        .unwrap();
    graph
        .set_fact_embeddings(&s, "longe.md", &[("fato longe", vec![-0.2, 1.0])])
        .await
        .unwrap();
    // An exactly opposite vector scores 0 and is dropped.
    graph
        .set_fact_embeddings(&s, "oposto.md", &[("fato oposto", vec![-1.0, 0.0])])
        .await
        .unwrap();
    let hits = graph.semantic_files(&s, &[1.0, 0.0], 5).await.unwrap();
    assert_eq!(
        hits.iter().map(|hit| hit.file.as_str()).collect::<Vec<_>>(),
        vec!["perto.md", "longe.md"]
    );
    assert!(
        (hits[0].score - 1.0).abs() < 1e-6,
        "identical vectors map to 1.0"
    );
    assert_eq!(canonical(hits)[0].2, strings(&["fato perto", "fato quase"]));
    // A vector of another dimension scores nothing.
    assert!(
        graph
            .semantic_files(&s, &[1.0, 0.0, 0.0], 5)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        graph
            .semantic_files(&s, &[1.0, 0.0], 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn replace_facts_retires_what_the_memory_no_longer_says(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    graph
        .replace_facts(&s, "a.md", &strings(&["um", "dois"]))
        .await
        .unwrap();
    graph
        .set_fact_embeddings(&s, "a.md", &[("dois", vec![1.0, 0.0])])
        .await
        .unwrap();
    graph
        .replace_facts(&s, "a.md", &strings(&["dois", "tres"]))
        .await
        .unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 2));
    // The survivor keeps its embedding: re-asserting a fact must not cost a re-embed.
    let hits = graph.semantic_files(&s, &[1.0, 0.0], 5).await.unwrap();
    assert_eq!(canonical(hits)[0].2, strings(&["dois"]));
    // What it no longer says is gone from keyword recall too.
    assert!(
        graph
            .keyword_files(&s, &strings(&["um"]), 5)
            .await
            .unwrap()
            .is_empty()
    );
    // A memory that does not exist is a no-op, not an error.
    graph
        .replace_facts(&s, "ausente.md", &strings(&["x"]))
        .await
        .unwrap();
    graph
        .replace_triples(&s, "ausente.md", &[triple("x", "uses", "y")])
        .await
        .unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 2));
    // An empty list retires everything.
    graph.replace_facts(&s, "a.md", &[]).await.unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 0));
}

async fn supersession_follows_source_mtime_then_file_name(graph: &impl Native, at: &Scopes) {
    // old.md claims `api uses sqlite`; new.md (newer) says `postgres supersedes sqlite`.
    let s = at.slug("newer");
    memories(graph, &s, &[("old.md", 10), ("new.md", 20)]).await;
    graph
        .replace_triples(&s, "old.md", &[triple("api", "uses", "sqlite")])
        .await
        .unwrap();
    graph
        .replace_triples(&s, "new.md", &[triple("postgres", "supersedes", "SQLite")])
        .await
        .unwrap();
    assert!(
        graph
            .facts_for_tokens(&s, &strings(&["api"]), 5)
            .await
            .unwrap()
            .is_empty()
    );

    // The reverse order of mtimes must NOT retire the claim.
    let s = at.slug("older");
    memories(graph, &s, &[("old.md", 30), ("new.md", 20)]).await;
    graph
        .replace_triples(&s, "old.md", &[triple("api", "uses", "sqlite")])
        .await
        .unwrap();
    graph
        .replace_triples(&s, "new.md", &[triple("postgres", "supersedes", "sqlite")])
        .await
        .unwrap();
    assert_eq!(
        graph
            .facts_for_tokens(&s, &strings(&["api"]), 5)
            .await
            .unwrap(),
        vec!["api uses sqlite"]
    );

    // Equal mtimes: the file name decides, in one direction only.
    let s = at.slug("tie");
    memories(graph, &s, &[("a.md", 5), ("b.md", 5)]).await;
    graph
        .replace_triples(&s, "a.md", &[triple("x", "supersedes", "y")])
        .await
        .unwrap();
    graph
        .replace_triples(&s, "b.md", &[triple("z", "supersedes", "y")])
        .await
        .unwrap();
    graph
        .replace_triples(
            &s,
            "a.md",
            &[triple("x", "supersedes", "y"), triple("p", "uses", "y")],
        )
        .await
        .unwrap();
    graph
        .replace_triples(
            &s,
            "b.md",
            &[triple("z", "supersedes", "y"), triple("q", "uses", "y")],
        )
        .await
        .unwrap();
    let live = graph
        .facts_for_tokens(&s, &strings(&["y"]), 10)
        .await
        .unwrap();
    assert!(live.contains(&"q uses y".to_string()), "{live:?}");
    assert!(!live.contains(&"p uses y".to_string()), "{live:?}");

    // set_memory_mtimes reorders before the sync, so the same writes then retire
    // the other side.
    let s = at.slug("backfill");
    memories(graph, &s, &[("old.md", 0), ("new.md", 0)]).await;
    graph
        .set_memory_mtimes(
            &s,
            &[("old.md".to_string(), 10), ("new.md".to_string(), 20)],
        )
        .await
        .unwrap();
    graph
        .replace_triples(&s, "old.md", &[triple("api", "uses", "sqlite")])
        .await
        .unwrap();
    graph
        .replace_triples(&s, "new.md", &[triple("postgres", "supersedes", "sqlite")])
        .await
        .unwrap();
    assert!(
        graph
            .facts_for_tokens(&s, &strings(&["api"]), 5)
            .await
            .unwrap()
            .is_empty()
    );
    // Supersession never reaches another store.
    let other = at.slug("newer-twin");
    memories(graph, &other, &[("old.md", 10)]).await;
    graph
        .replace_triples(&other, "old.md", &[triple("api", "uses", "sqlite")])
        .await
        .unwrap();
    let s = at.slug("newer");
    graph
        .replace_triples(&s, "new.md", &[triple("postgres", "supersedes", "sqlite")])
        .await
        .unwrap();
    assert_eq!(
        graph
            .facts_for_tokens(&other, &strings(&["api"]), 5)
            .await
            .unwrap(),
        vec!["api uses sqlite"]
    );
}

async fn a_memory_never_retires_its_own_siblings(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 5)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                triple("novo", "supersedes", "velho"),
                triple("app", "uses", "velho"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        graph
            .facts_for_tokens(&s, &strings(&["app"]), 5)
            .await
            .unwrap(),
        vec!["app uses velho"]
    );
}

async fn retired_triples_leave_when_the_memory_stops_asserting_them(
    graph: &impl Native,
    at: &Scopes,
) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[triple("a", "uses", "b"), triple("c", "uses", "d")],
        )
        .await
        .unwrap();
    graph
        .replace_triples(&s, "a.md", &[triple("c", "uses", "d")])
        .await
        .unwrap();
    // The retired triple is gone, entities included.
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 2, 1));
    // An invalid relation is never written.
    graph
        .replace_triples(&s, "a.md", &[triple("c", "not_a_relation", "d")])
        .await
        .unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 0));
    graph
        .replace_triples(&s, "a.md", &[triple("c", "uses", "d")])
        .await
        .unwrap();
    graph.replace_triples(&s, "a.md", &[]).await.unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 0));
}

async fn the_commit_marker_is_only_valid_after_the_last_write(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1)]).await;
    assert!(
        !graph
            .memory_is_current(&s, "a.md", "sha1", "space")
            .await
            .unwrap()
    );
    graph
        .mark_memory_current(&s, "a.md", "sha1", "space")
        .await
        .unwrap();
    assert!(
        graph
            .memory_is_current(&s, "a.md", "sha1", "space")
            .await
            .unwrap()
    );
    assert!(
        !graph
            .memory_is_current(&s, "a.md", "sha2", "space")
            .await
            .unwrap()
    );
    assert!(
        !graph
            .memory_is_current(&s, "a.md", "sha1", "other")
            .await
            .unwrap()
    );
    assert!(
        !graph
            .memory_is_current(&at.slug("outro"), "a.md", "sha1", "space")
            .await
            .unwrap()
    );
    // Opening a new generation clears the marker (an interrupted sync stays retryable).
    graph
        .upsert_memory(&s, "a.md", "a.md", "", "novo corpo", 2)
        .await
        .unwrap();
    assert!(
        !graph
            .memory_is_current(&s, "a.md", "sha1", "space")
            .await
            .unwrap()
    );
    assert!(graph.synced_files(&s).await.unwrap().is_empty());
}

async fn pruning_a_memory_takes_its_facts_and_triples_with_it(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1), ("b.md", 1)]).await;
    graph
        .replace_facts(&s, "a.md", &strings(&["fato a"]))
        .await
        .unwrap();
    graph
        .replace_triples(&s, "a.md", &[triple("a", "uses", "b")])
        .await
        .unwrap();
    graph
        .replace_facts(&s, "b.md", &strings(&["fato b"]))
        .await
        .unwrap();
    // The same file names in another store survive.
    let other = at.slug("outro");
    memories(graph, &other, &[("a.md", 1)]).await;
    graph.prune_missing(&s, &strings(&["b.md"])).await.unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::new(1, 0, 1));
    assert_eq!(
        graph
            .keyword_files(&s, &strings(&["fato"]), 5)
            .await
            .unwrap()
            .iter()
            .map(|hit| hit.file.as_str())
            .collect::<Vec<_>>(),
        vec!["b.md"]
    );
    assert_eq!(graph.stats(&other).await.unwrap(), GraphStats::new(1, 0, 0));
    graph.prune_missing(&s, &[]).await.unwrap();
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::default());
}

async fn stats_count_one_scope_and_match_the_api_shape(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1), ("b.md", 1)]).await;
    graph
        .replace_facts(&s, "a.md", &strings(&["fato um", "fato dois"]))
        .await
        .unwrap();
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                triple("Gateway", "uses", "Tailscale"),
                triple("gateway", "hosts", "LND"),
                NativeTriple {
                    temporal: "formerly".into(),
                    ..triple("antigo", "uses", "coisa")
                },
            ],
        )
        .await
        .unwrap();
    let other = at.slug("outro");
    graph
        .upsert_memory(&other, "z.md", "z", "", "corpo", 1)
        .await
        .unwrap();
    graph
        .replace_triples(&other, "z.md", &[triple("x", "uses", "y")])
        .await
        .unwrap();
    let foreign = at.foreign("s");
    graph
        .upsert_memory(&foreign, "a.md", "a", "", "corpo", 1)
        .await
        .unwrap();
    // episodes: two memories. entities: gateway, tailscale, lnd, antigo, coisa
    // (case-folded, closed triples still name entities). facts: 2 facts + 2 live
    // triples.
    let stats = graph.stats(&s).await.unwrap();
    assert_eq!(stats, GraphStats::new(2, 5, 4));
    assert_eq!(
        serde_json::to_value(stats).unwrap(),
        serde_json::json!({"episodes": 2, "entities": 5, "facts": 4})
    );
    assert_eq!(graph.stats(&other).await.unwrap(), GraphStats::new(1, 2, 1));
    assert_eq!(
        graph.stats(&foreign).await.unwrap(),
        GraphStats::new(1, 0, 0)
    );
    assert_eq!(
        graph.stats(&at.slug("vazio")).await.unwrap(),
        GraphStats::default()
    );
}

async fn neighbors_are_live_triples_of_the_named_entity_in_write_order(
    graph: &impl Native,
    at: &Scopes,
) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1), ("b.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "b.md",
            &[
                triple("Gateway", "hosts", "lnd"),
                triple("unbound", "runs_on", "gateway"),
                triple("lnd", "uses", "tailscale"),
                NativeTriple {
                    temporal: "formerly".into(),
                    ..triple("gateway", "uses", "antigo")
                },
                NativeTriple {
                    confidence: 0.1,
                    ..triple("gateway", "uses", "duvidoso")
                },
            ],
        )
        .await
        .unwrap();
    // Written after b.md although it sorts first: write order, not file order.
    graph
        .replace_triples(&s, "a.md", &[triple("adguard", "uses", "GATEWAY")])
        .await
        .unwrap();
    let other = at.slug("outro");
    memories(graph, &other, &[("z.md", 1)]).await;
    graph
        .replace_triples(&other, "z.md", &[triple("gateway", "uses", "alheio")])
        .await
        .unwrap();

    let neighbors = graph.neighbors(&s, "GATEWAY", 50).await.unwrap();
    assert_eq!(
        neighbors,
        vec![
            Neighbor::new("hosts", "lnd", "Gateway hosts lnd"),
            Neighbor::new("runs_on", "unbound", "unbound runs_on gateway"),
            Neighbor::new("uses", "adguard", "adguard uses GATEWAY"),
        ]
    );
    // Rewriting a triple keeps its place.
    graph
        .replace_triples(
            &s,
            "b.md",
            &[
                triple("unbound", "runs_on", "gateway"),
                triple("Gateway", "hosts", "lnd"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(graph.neighbors(&s, "gateway", 50).await.unwrap(), neighbors);
    assert_eq!(graph.neighbors(&s, "gateway", 1).await.unwrap().len(), 1);
    assert!(graph.neighbors(&s, "gatewa", 50).await.unwrap().is_empty());
    assert_eq!(
        graph.neighbors(&other, "gateway", 50).await.unwrap(),
        vec![Neighbor::new("uses", "alheio", "gateway uses alheio")]
    );
}

async fn evidence_is_per_file_state_and_live_entities_of_one_scope(
    graph: &impl Native,
    at: &Scopes,
) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1), ("b.md", 1), ("c.md", 1)]).await;
    graph
        .replace_triples(
            &s,
            "a.md",
            &[
                triple("Gateway", "uses", "Tailscale"),
                triple("gateway", "hosts", "LND"),
                NativeTriple {
                    temporal: "formerly".into(),
                    ..triple("antigo", "uses", "coisa")
                },
                NativeTriple {
                    confidence: 0.1,
                    ..triple("duvidoso", "uses", "coisa")
                },
            ],
        )
        .await
        .unwrap();
    graph
        .replace_facts(&s, "a.md", &strings(&["um fato"]))
        .await
        .unwrap();
    graph
        .mark_memory_current(&s, "a.md", "sha", "space")
        .await
        .unwrap();
    graph
        .replace_triples(&s, "b.md", &[triple("Unbound", "runs_on", "Gateway")])
        .await
        .unwrap();
    let other = at.slug("outro");
    memories(graph, &other, &[("a.md", 1)]).await;
    graph
        .replace_triples(&other, "a.md", &[triple("alheio", "uses", "intruso")])
        .await
        .unwrap();
    graph
        .mark_memory_current(&other, "a.md", "sha", "space")
        .await
        .unwrap();
    let foreign = at.foreign("s");
    memories(graph, &foreign, &[("z.md", 1)]).await;
    graph
        .replace_triples(&foreign, "z.md", &[triple("de", "uses", "outro tenant")])
        .await
        .unwrap();

    assert_eq!(
        graph.evidence(&s).await.unwrap(),
        vec![
            FileEvidence::new(
                "a.md",
                EvidenceState::Indexed,
                strings(&["Gateway", "LND", "Tailscale", "gateway"])
            ),
            FileEvidence::new(
                "b.md",
                EvidenceState::Partial,
                strings(&["Gateway", "Unbound"])
            ),
            FileEvidence::new("c.md", EvidenceState::Partial, Vec::new()),
        ]
    );
    assert_eq!(
        graph.evidence(&other).await.unwrap(),
        vec![FileEvidence::new(
            "a.md",
            EvidenceState::Indexed,
            strings(&["alheio", "intruso"])
        )]
    );
    assert!(graph.evidence(&at.slug("vazio")).await.unwrap().is_empty());
    // Triples a memory stops asserting leave its entity list.
    graph
        .replace_triples(&s, "a.md", &[triple("C", "uses", "D")])
        .await
        .unwrap();
    assert_eq!(
        graph.evidence(&s).await.unwrap()[0],
        FileEvidence::new("a.md", EvidenceState::Indexed, strings(&["C", "D"]))
    );
}

async fn synced_files_are_the_committed_ones(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    memories(graph, &s, &[("a.md", 1), ("b.md", 1), ("c.md", 1)]).await;
    graph
        .mark_memory_current(&s, "b.md", "sha", "space")
        .await
        .unwrap();
    graph
        .mark_memory_current(&s, "a.md", "sha", "space")
        .await
        .unwrap();
    let other = at.slug("outro");
    memories(graph, &other, &[("c.md", 1)]).await;
    graph
        .mark_memory_current(&other, "c.md", "sha", "space")
        .await
        .unwrap();
    let mut synced = graph.synced_files(&s).await.unwrap();
    synced.sort_by(|a, b| a.file.cmp(&b.file));
    assert_eq!(
        synced
            .iter()
            .map(|file| (file.file.as_str(), file.synced_at.is_some()))
            .collect::<Vec<_>>(),
        vec![("a.md", true), ("b.md", true)]
    );
    assert_eq!(
        graph
            .pending_count(&s, &strings(&["a.md", "b.md", "c.md", "d.md"]))
            .await
            .unwrap(),
        2
    );
}

async fn a_backend_serves_exactly_what_it_declares(graph: &impl Native, at: &Scopes) {
    let s = at.main();
    for capability in graph.addon().descriptor().capabilities {
        assert!(graph.supports(*capability), "{}", capability.name());
    }
    assert_eq!(
        graph.addon().descriptor().capabilities,
        GraphAddon::Sqlite.descriptor().capabilities,
        "every native backend declares SQLite's capabilities"
    );
    // Every read answers Ok on an empty store.
    assert!(
        graph
            .facts_for_tokens(&s, &strings(&["gateway"]), 5)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        graph
            .keyword_files(&s, &strings(&["gateway"]), 5)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        graph
            .semantic_files(&s, &[1.0, 0.0], 5)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(graph.stats(&s).await.unwrap(), GraphStats::default());
    assert!(graph.neighbors(&s, "gateway", 5).await.unwrap().is_empty());
    assert!(graph.evidence(&s).await.unwrap().is_empty());
    assert!(graph.synced_files(&s).await.unwrap().is_empty());
    graph.set_memory_mtimes(&s, &[]).await.unwrap();
    graph.set_fact_embeddings(&s, "a.md", &[]).await.unwrap();
    graph.prune_missing(&s, &[]).await.unwrap();
}

/// A deterministic store with overlapping names, closed and quarantined triples,
/// supersession, shared fact texts, embeddings and a second store, for the
/// differential test.
#[cfg_attr(not(feature = "neo4j"), allow(dead_code))]
async fn generated_store(graph: &impl Native, at: &Scopes) {
    let words = [
        "gateway",
        "unbound",
        "tailscale",
        "lnd",
        "postgres",
        "sqlite",
        "adguard",
        "traefik",
        "qdrant",
        "neo4j",
        "gpuhost",
        "labhost",
    ];
    let relations = ["uses", "runs_on", "hosts", "depends_on", "supersedes"];
    for (store, slug) in ["s", "outro"].iter().enumerate() {
        let scope = at.slug(slug);
        let files: Vec<(String, i64)> = (0..12)
            .map(|n| (format!("m{n:02}.md"), ((n * 7 + store) % 5) as i64))
            .collect();
        for (n, (file, mtime)) in files.iter().enumerate() {
            let w = |k: usize| words[(n * 3 + k + store) % words.len()];
            graph
                .upsert_memory(
                    &scope,
                    file,
                    &format!("{} {}", w(0), w(1)),
                    &format!("about {}", w(2)),
                    &format!("{} talks to {} via {}-relay", w(0), w(3), w(4)),
                    *mtime,
                )
                .await
                .unwrap();
        }
        let listed: Vec<(String, i64)> = files.clone();
        graph.set_memory_mtimes(&scope, &listed).await.unwrap();
        for (n, (file, _)) in files.iter().enumerate() {
            let w = |k: usize| words[(n * 5 + k + store) % words.len()];
            let facts = vec![
                format!("{} is reached through {}", w(0), w(1)),
                format!("the {} node", w(2)),
                // the same text in several memories
                "shared fact text".to_string(),
            ];
            graph.replace_facts(&scope, file, &facts).await.unwrap();
            let points: Vec<(&str, Vec<f32>)> = facts
                .iter()
                .enumerate()
                .filter(|(k, _)| (n + k) % 3 != 0)
                .map(|(k, text)| {
                    let a = ((n * 13 + k * 7) % 11) as f32 - 5.0;
                    let b = ((n * 3 + k * 11) % 7) as f32 - 3.0;
                    (text.as_str(), vec![a, b, 1.0])
                })
                .collect();
            graph
                .set_fact_embeddings(&scope, file, &points)
                .await
                .unwrap();
            let mut triples: Vec<NativeTriple> = (0..4)
                .map(|k| triple(w(k), relations[(n + k) % 4], &format!("{}-svc", w(k + 1))))
                .collect();
            triples.push(NativeTriple {
                temporal: if n % 2 == 0 { "formerly" } else { "current" }.into(),
                confidence: if n % 3 == 0 { 0.2 } else { 0.9 },
                ..triple(&w(2).to_uppercase(), "uses", w(4))
            });
            if n % 4 == 1 {
                triples.push(triple("new-thing", "supersedes", &format!("{}-svc", w(1))));
            }
            graph.replace_triples(&scope, file, &triples).await.unwrap();
            if n % 3 != 2 {
                graph
                    .mark_memory_current(&scope, file, "sha", "space")
                    .await
                    .unwrap();
            }
        }
        // a second pass that changes a few memories, as a re-sync would
        for (n, (file, _)) in files.iter().enumerate().filter(|(n, _)| n % 5 == 0) {
            let w = |k: usize| words[(n + k + store) % words.len()];
            graph
                .replace_facts(&scope, file, &[format!("{} replaced", w(0))])
                .await
                .unwrap();
            graph
                .replace_triples(&scope, file, &[triple(w(1), "hosts", w(2))])
                .await
                .unwrap();
        }
        let keep: Vec<String> = files
            .iter()
            .filter(|(file, _)| file != "m07.md")
            .map(|(file, _)| file.clone())
            .collect();
        graph.prune_missing(&scope, &keep).await.unwrap();
    }
}

/// Every read the contract has, over a spread of queries, in a comparable form.
#[cfg_attr(not(feature = "neo4j"), allow(dead_code))]
async fn every_read(graph: &impl Native, at: &Scopes) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    let queries: [&[&str]; 9] = [
        &["gateway"],
        &["unbound", "lnd"],
        &["svc"],
        &["gateway-svc"],
        &["relay"],
        &["shared"],
        &["neo4j", "neo4j", "qdrant"],
        &["about"],
        &["nothing-matches"],
    ];
    for slug in ["s", "outro", "vazio"] {
        let s = at.slug(slug);
        for query in queries {
            let tokens = strings(query);
            for limit in [1, 3, 50] {
                out.insert(
                    format!("{slug}/facts/{query:?}/{limit}"),
                    serde_json::json!(graph.facts_for_tokens(&s, &tokens, limit).await.unwrap()),
                );
                out.insert(
                    format!("{slug}/keyword/{query:?}/{limit}"),
                    serde_json::json!(canonical(
                        graph.keyword_files(&s, &tokens, limit).await.unwrap()
                    )),
                );
            }
        }
        for (n, vector) in [
            vec![1.0, 0.0, 1.0],
            vec![-3.0, 2.0, 1.0],
            vec![0.0, 0.0, 1.0],
        ]
        .iter()
        .enumerate()
        {
            for limit in [1, 50] {
                let hits = canonical(graph.semantic_files(&s, vector, limit).await.unwrap())
                    .into_iter()
                    // scores agree to f32 precision (Neo4j stores embeddings as f64)
                    .map(|(file, score, facts)| (file, (score * 1e5).round() / 1e5, facts))
                    .collect::<Vec<_>>();
                out.insert(
                    format!("{slug}/semantic/{n}/{limit}"),
                    serde_json::json!(hits),
                );
            }
        }
        out.insert(
            format!("{slug}/stats"),
            serde_json::to_value(graph.stats(&s).await.unwrap()).unwrap(),
        );
        for entity in ["gateway", "GATEWAY-SVC", "new-thing", "lnd-svc", "x"] {
            for limit in [1, 50] {
                out.insert(
                    format!("{slug}/neighbors/{entity}/{limit}"),
                    serde_json::to_value(graph.neighbors(&s, entity, limit).await.unwrap())
                        .unwrap(),
                );
            }
        }
        out.insert(
            format!("{slug}/evidence"),
            serde_json::to_value(graph.evidence(&s).await.unwrap()).unwrap(),
        );
        let mut synced: Vec<String> = graph
            .synced_files(&s)
            .await
            .unwrap()
            .into_iter()
            .map(|synced| synced.file)
            .collect();
        synced.sort();
        out.insert(format!("{slug}/synced"), serde_json::json!(synced));
        for file in ["m00.md", "m01.md", "m02.md", "m07.md"] {
            out.insert(
                format!("{slug}/current/{file}"),
                serde_json::json!(
                    graph
                        .memory_is_current(&s, file, "sha", "space")
                        .await
                        .unwrap()
                ),
            );
        }
    }
    serde_json::Value::Object(out)
}

/// The scenario list, once, for both legs.
macro_rules! scenarios {
    ($leg:ident) => {
        $leg!(
            a_token_matches_whole_words_only,
            an_exact_match_outranks_a_partial_one_and_support_breaks_ties,
            at_most_three_triple_facts_per_token_and_the_limit_applies,
            closed_quarantined_and_other_scopes_never_surface,
            keyword_files_score_text_facts_and_triples,
            semantic_files_rank_by_best_fact_per_memory,
            replace_facts_retires_what_the_memory_no_longer_says,
            supersession_follows_source_mtime_then_file_name,
            a_memory_never_retires_its_own_siblings,
            retired_triples_leave_when_the_memory_stops_asserting_them,
            the_commit_marker_is_only_valid_after_the_last_write,
            pruning_a_memory_takes_its_facts_and_triples_with_it,
            stats_count_one_scope_and_match_the_api_shape,
            neighbors_are_live_triples_of_the_named_entity_in_write_order,
            evidence_is_per_file_state_and_live_entities_of_one_scope,
            synced_files_are_the_committed_ones,
            a_backend_serves_exactly_what_it_declares,
        );
    };
}

mod sqlite {
    use super::*;

    macro_rules! sqlite_leg {
        ($($name:ident),* $(,)?) => {
            $(
                #[tokio::test]
                async fn $name() {
                    let graph = SqliteGraph::open_in_memory().unwrap();
                    assert_eq!(graph.addon(), GraphAddon::Sqlite);
                    super::$name(&graph, &Scopes::new("t")).await;
                }
            )*
        };
    }

    scenarios!(sqlite_leg);

    /// `engram-graph-copy`'s SQLite ends: a store exported and imported elsewhere
    /// has its source's manifest and answers every read the same.
    #[tokio::test]
    async fn a_copy_reads_like_its_source_and_has_its_manifest() {
        let at = Scopes::new("t");
        let source = SqliteGraph::open_in_memory().unwrap();
        generated_store(&source, &at).await;
        let copy = SqliteGraph::open_in_memory().unwrap();
        for slug in GENERATED_SLUGS {
            let scope = at.slug(slug);
            let set = source.export(&scope).unwrap().normalized();
            copy.import(&scope, &set.memories, &set.facts, &set.triples)
                .unwrap();
            assert_eq!(copy.export(&scope).unwrap().manifest(), set.manifest());
        }
        assert_eq!(every_read(&source, &at).await, every_read(&copy, &at).await);
        let main = source.export(&at.main()).unwrap().manifest();
        assert!(main.triples > 0 && main.facts_embedded > 0, "{main:?}");
        // Copying again replaces the scope; it does not add to it.
        let set = source.export(&at.main()).unwrap();
        copy.import(&at.main(), &set.memories, &set.facts, &set.triples)
            .unwrap();
        assert_eq!(copy.export(&at.main()).unwrap().manifest(), main);
    }

    /// A source graph file is read without being written, and a missing one is an
    /// error, not a new empty graph.
    #[tokio::test]
    async fn a_source_file_is_opened_read_only() {
        let dir = std::env::temp_dir().join(format!("engram-copy-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("graph.db");
        let at = Scopes::new("t");
        {
            let graph = SqliteGraph::open(&path).unwrap();
            generated_store(&graph, &at).await;
        }
        let before = std::fs::read(&path).unwrap();
        let graph = SqliteGraph::open_read_only(&path).unwrap();
        assert!(graph.export(&at.main()).unwrap().manifest().memories > 0);
        assert!(
            graph
                .upsert_memory(&at.main(), "x.md", "x", "", "", 1)
                .is_err()
        );
        drop(graph);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let missing = dir.join("missing.db");
        assert!(SqliteGraph::open_read_only(&missing).is_err());
        assert!(!missing.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// The stores `generated_store` writes.
const GENERATED_SLUGS: [&str; 3] = ["s", "outro", "vazio"];

#[cfg(feature = "neo4j")]
#[path = "common/live_guard.rs"]
#[allow(dead_code)]
mod live_guard;

#[cfg(feature = "neo4j")]
mod neo4j {
    use super::*;
    use engram_graph::neo4j::{CypherHttp, explicit_endpoint};
    use engram_graph::neo4j_native::Neo4jGraph;
    use std::time::Duration;

    /// The test server, or `None` (the test then skips) when none is configured. The
    /// loopback ports a deployed engram's own Neo4j publishes are refused, as in
    /// `graphiti_live.rs`: these tests write.
    fn server() -> Option<CypherHttp> {
        let base = std::env::var("ENGRAM_TEST_NEO4J_HTTP").ok()?;
        if let Err(refusal) = super::live_guard::refuse_live_neo4j(&base, 80) {
            panic!("{refusal}");
        }
        let user = std::env::var("ENGRAM_TEST_NEO4J_USER").unwrap_or_else(|_| "neo4j".into());
        let password = std::env::var("ENGRAM_TEST_NEO4J_PASSWORD").unwrap_or_default();
        let endpoint = explicit_endpoint(&base, "neo4j").expect("ENGRAM_TEST_NEO4J_HTTP");
        Some(CypherHttp::new(endpoint, user, password, Some(Duration::from_secs(60))).unwrap())
    }

    fn graph(cypher: &CypherHttp) -> Neo4jGraph {
        Neo4jGraph::with_transport(cypher.clone(), cypher.clone())
    }

    /// Delete everything this test's tenants wrote (and nothing else).
    async fn clean(cypher: &CypherHttp, tenant: &str) {
        cypher
            .rows(
                "MATCH (n) WHERE n.tenant = $tenant OR n.tenant = $tenant + '-u' \
                 DETACH DELETE n",
                serde_json::json!({ "tenant": tenant }),
            )
            .await
            .unwrap();
    }

    fn tenant(test: &str) -> String {
        format!("conf-{test}-{}", std::process::id())
    }

    macro_rules! neo4j_leg {
        ($($name:ident),* $(,)?) => {
            $(
                #[tokio::test]
                async fn $name() {
                    let Some(cypher) = server() else {
                        eprintln!("skip: ENGRAM_TEST_NEO4J_HTTP is not set");
                        return;
                    };
                    let tenant = tenant(stringify!($name));
                    clean(&cypher, &tenant).await;
                    let graph = graph(&cypher);
                    assert_eq!(graph.addon(), GraphAddon::Neo4j);
                    super::$name(&graph, &Scopes::new(&tenant)).await;
                    clean(&cypher, &tenant).await;
                }
            )*
        };
    }

    scenarios!(neo4j_leg);

    /// The same generated store written to both backends answers every read the
    /// same.
    #[tokio::test]
    async fn every_read_matches_sqlite() {
        let Some(cypher) = server() else {
            eprintln!("skip: ENGRAM_TEST_NEO4J_HTTP is not set");
            return;
        };
        let tenant = tenant("every_read_matches_sqlite");
        clean(&cypher, &tenant).await;
        let at = Scopes::new(&tenant);
        let neo = graph(&cypher);
        let lite = SqliteGraph::open_in_memory().unwrap();
        generated_store(&neo, &at).await;
        generated_store(&lite, &at).await;
        let (from_neo, from_lite) = (every_read(&neo, &at).await, every_read(&lite, &at).await);
        clean(&cypher, &tenant).await;
        let (neo, lite) = (
            from_neo.as_object().unwrap(),
            from_lite.as_object().unwrap(),
        );
        assert_eq!(neo.len(), lite.len());
        let differing: Vec<String> = lite
            .iter()
            .filter(|(key, value)| neo.get(*key) != Some(value))
            .map(|(key, value)| format!("{key}\n  sqlite: {value}\n  neo4j:  {}", neo[key]))
            .collect();
        assert!(
            differing.is_empty(),
            "{} of {} reads differ:\n{}",
            differing.len(),
            lite.len(),
            differing.join("\n")
        );
        // The comparison is not vacuous.
        assert!(
            lite.values()
                .filter(|value| value.as_array().is_some_and(|a| !a.is_empty()))
                .count()
                > 50
        );
    }

    /// A graph 1.4 wrote, with its orphans and entity nodes, reads as SQLite reads
    /// the same store imported by `engram-graph-to-sqlite`.
    #[tokio::test]
    async fn a_graph_written_by_1_4_reads_as_its_sqlite_copy() {
        let Some(cypher) = server() else {
            eprintln!("skip: ENGRAM_TEST_NEO4J_HTTP is not set");
            return;
        };
        let tenant = tenant("a_graph_written_by_1_4_reads_as_its_sqlite_copy");
        clean(&cypher, &tenant).await;
        // The shapes 1.4 left: a fact with subject/object (an imported Graphiti fact,
        // `legacy_name`), a retired fact whose HAS_FACT edge was deleted (an orphan
        // with valid_until), a superseded triple still linked, EngramEntity nodes,
        // datetime timestamps, no `seq`.
        cypher
            .transaction(&[(
                "CREATE (m:EngramMemory {tenant: $tenant, slug: 's', file: 'a.md', name: 'gateway', \
                   description: 'dns', body: 'unbound local', source_mtime: 1, sha: 'sha', \
                   embedding_space: 'space', native_triple_version: 2, \
                   native_triples_synced_at: datetime()}) \
                 CREATE (m)-[:HAS_FACT]->(:EngramFact {tenant: $tenant, slug: 's', memory_file: 'a.md', \
                   text: 'gateway resolves via unbound', legacy_name: 'RESOLVES_VIA', \
                   subject: 'Gateway', object: 'Unbound', embedding: [1.0, 0.0], \
                   created_at: datetime(), valid_from: datetime()}) \
                 CREATE (:EngramFact {tenant: $tenant, slug: 's', memory_file: 'a.md', \
                   text: 'orphaned old fact about gateway', subject: 'gateway', \
                   embedding: [1.0, 0.0], valid_until: datetime()}) \
                 CREATE (m)-[:HAS_TRIPLE]->(t:EngramTriple {tenant: $tenant, slug: 's', \
                   memory_file: 'a.md', key: 'k1', subject: 'unbound', relation: 'runs_on', \
                   object: 'gateway', confidence: 0.95, temporal: 'current', status: 'active', \
                   created_at: datetime()}) \
                 CREATE (m)-[:HAS_TRIPLE]->(:EngramTriple {tenant: $tenant, slug: 's', \
                   memory_file: 'a.md', key: 'k2', subject: 'gateway', relation: 'uses', \
                   object: 'bind', confidence: 0.95, temporal: 'current', status: 'superseded', \
                   created_at: datetime(), valid_until: datetime()}) \
                 MERGE (e:EngramEntity {tenant: $tenant, name: 'unbound'}) MERGE (t)-[:SUBJECT]->(e)",
                serde_json::json!({ "tenant": tenant }),
            )])
            .await
            .unwrap();
        let neo = graph(&cypher);
        let lite = SqliteGraph::open_in_memory().unwrap();
        let scope = GraphScope::unchecked(tenant.clone(), "s");
        // What `engram-graph-to-sqlite` reads out of the same graph.
        let reader = engram_graph::neo4j::Neo4jReader::with_endpoint(
            "bolt://127.0.0.1:7687",
            "neo4j",
            std::env::var("ENGRAM_TEST_NEO4J_USER").unwrap_or_else(|_| "neo4j".into()),
            std::env::var("ENGRAM_TEST_NEO4J_PASSWORD").unwrap_or_default(),
            Some(&std::env::var("ENGRAM_TEST_NEO4J_HTTP").unwrap()),
        )
        .unwrap();
        let memories = reader.export_native_memories(&scope).await.unwrap();
        let facts = reader.export_native_facts(&scope, 0, 1000).await.unwrap();
        let triples = reader.export_native_triples(&scope).await.unwrap();
        lite.import(&scope, &memories, &facts, &triples).unwrap();
        let at = Scopes::new(&tenant);
        let (from_neo, from_lite) = (every_read(&neo, &at).await, every_read(&lite, &at).await);
        // The orphan is never read, by either.
        assert!(!from_neo.to_string().contains("orphaned"));
        assert_eq!(from_neo, from_lite);
        // Branch B of the facts query (a fact whose subject IS the token) is served.
        assert_eq!(
            neo.facts_for_tokens(&scope, &strings(&["gateway"]), 5)
                .await
                .unwrap(),
            vec!["gateway resolves via unbound", "unbound runs_on gateway"]
        );
        // The 1.4 commit marker is current for the 2.0 writer.
        assert!(
            neo.memory_is_current(&scope, "a.md", "sha", "space")
                .await
                .unwrap()
        );
        clean(&cypher, &tenant).await;
        cypher
            .rows(
                "MATCH (e:EngramEntity {tenant: $tenant}) DETACH DELETE e",
                serde_json::json!({ "tenant": tenant }),
            )
            .await
            .unwrap();
    }

    /// sqlite -> neo4j -> sqlite: every hop has the first one's manifest, and the
    /// Neo4j copy answers every read as its SQLite source does (neighbour order
    /// included, through `seq`).
    #[tokio::test]
    async fn a_copy_round_trips_through_neo4j() {
        let Some(cypher) = server() else {
            eprintln!("skip: ENGRAM_TEST_NEO4J_HTTP is not set");
            return;
        };
        let tenant = tenant("a_copy_round_trips_through_neo4j");
        clean(&cypher, &tenant).await;
        let at = Scopes::new(&tenant);
        let lite = SqliteGraph::open_in_memory().unwrap();
        generated_store(&lite, &at).await;
        let neo = graph(&cypher);
        let back = SqliteGraph::open_in_memory().unwrap();
        for slug in GENERATED_SLUGS {
            let scope = at.slug(slug);
            let set = lite.export(&scope).unwrap().normalized();
            let manifest = set.manifest();
            neo.import(&scope, &set).await.unwrap();
            let read = engram_graph::copy::read_neo4j(&cypher, &scope)
                .await
                .unwrap();
            assert_eq!(read.manifest(), manifest, "{slug}");
            back.import(&scope, &read.memories, &read.facts, &read.triples)
                .unwrap();
            assert_eq!(back.export(&scope).unwrap().manifest(), manifest, "{slug}");
        }
        let expected = every_read(&lite, &at).await;
        assert_eq!(every_read(&neo, &at).await, expected);
        assert_eq!(every_read(&back, &at).await, expected);
        // A second copy replaces the scope.
        let set = lite.export(&at.main()).unwrap();
        neo.import(&at.main(), &set).await.unwrap();
        let read = engram_graph::copy::read_neo4j(&cypher, &at.main())
            .await
            .unwrap();
        assert_eq!(read.manifest(), set.manifest());
        clean(&cypher, &tenant).await;
    }

    async fn clean_groups(cypher: &CypherHttp, tenant: &str) {
        cypher
            .rows(
                "MATCH (n) WHERE n.group_id IN [$tenant, $tenant + '-u'] DETACH DELETE n",
                serde_json::json!({ "tenant": tenant }),
            )
            .await
            .unwrap();
    }

    fn store_file(file: &str, bytes: &str) -> engram_graph::copy::StoreFile {
        engram_graph::copy::StoreFile {
            file: file.into(),
            bytes: bytes.as_bytes().to_vec(),
            name: format!("name of {file}"),
            description: "desc".into(),
            body: bytes.into(),
            source_mtime: Some(7),
        }
    }

    /// A Graphiti graph is copied store-driven: only the episode that ingested a
    /// file's current bytes seeds it, its facts only, live beating superseded,
    /// secrets redacted; edited and never-ingested files are reported; another
    /// group is never read; and the source is not written.
    #[tokio::test]
    async fn a_graphiti_graph_is_copied_store_driven() {
        use engram_graph::copy::{GraphitiOptions, memory_sha, read_graphiti, read_neo4j};
        let Some(cypher) = server() else {
            eprintln!("skip: ENGRAM_TEST_NEO4J_HTTP is not set");
            return;
        };
        let tenant = tenant("a_graphiti_graph_is_copied_store_driven");
        clean(&cypher, &tenant).await;
        clean_groups(&cypher, &tenant).await;
        cypher
            .transaction(&[(
                "CREATE (:Episodic {group_id: $t, uuid: 'ep-a1', file: 'a.md', source_md: 'A v1'}) \
                 CREATE (:Episodic {group_id: $t, uuid: 'ep-a2', file: 'a.md', source_md: 'A v2'}) \
                 CREATE (:Episodic {group_id: $t, uuid: 'ep-b1', file: 'b.md', source_md: 'B v1'}) \
                 CREATE (:Episodic {group_id: $t, uuid: 'ep-d1', file: 'd.md', source_md: 'D'}) \
                 CREATE (:Episodic {group_id: $u, uuid: 'ep-x', file: 'a.md', source_md: 'A v2'}) \
                 CREATE (g:Entity {group_id: $t, name: 'Gateway'}) \
                 CREATE (n:Entity {group_id: $t, name: 'Unbound'}) \
                 CREATE (b:Entity {group_id: $t, name: 'bind'}) \
                 CREATE (svc:Entity {group_id: $t, name: 'svc'}) \
                 CREATE (gx:Entity {group_id: $u, name: 'Gateway'}) \
                 CREATE (nx:Entity {group_id: $u, name: 'Unbound'}) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'RESOLVES_VIA', \
                   fact: 'gateway resolves via unbound', episodes: ['ep-a2'], \
                   fact_embedding: [1.0, 0.0]}]->(n) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'RESOLVES_VIA', \
                   fact: 'gateway resolves via unbound', episodes: ['ep-a2'], \
                   fact_embedding: [0.5, 0.5], invalid_at: datetime('2026-01-01T00:00:00Z')}]->(n) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'USED', fact: 'gateway used bind', \
                   episodes: ['ep-a2'], fact_embedding: [0.0, 1.0], \
                   expired_at: datetime('2026-01-01T00:00:00Z')}]->(b) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'OLD', fact: 'old fact from v1', \
                   episodes: ['ep-a1'], fact_embedding: [1.0, 1.0]}]->(n) \
                 CREATE (svc)-[:RELATES_TO {group_id: $t, name: 'USES', \
                   fact: 'svc uses api_key=sk-proj-abcdefghijklmnopqrstuvwxyz1234', \
                   episodes: ['ep-a2'], fact_embedding: [1.0, 0.0]}]->(n) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'B', fact: 'b fact', \
                   episodes: ['ep-b1'], fact_embedding: [1.0, 0.0]}]->(n) \
                 CREATE (g)-[:RELATES_TO {group_id: $t, name: 'D', fact: 'd fact', \
                   episodes: ['ep-d1'], fact_embedding: [0.0, 1.0]}]->(n) \
                 CREATE (gx)-[:RELATES_TO {group_id: $u, name: 'X', fact: 'foreign fact', \
                   episodes: ['ep-x'], fact_embedding: [1.0, 0.0]}]->(nx)",
                serde_json::json!({ "t": tenant, "u": format!("{tenant}-u") }),
            )])
            .await
            .unwrap();
        let source_shape = "MATCH (n) WHERE n.group_id IN [$t, $t + '-u'] \
             OPTIONAL MATCH (n)-[r]->() RETURN count(DISTINCT n), count(r)";
        let before = cypher
            .rows(source_shape, serde_json::json!({ "t": tenant }))
            .await
            .unwrap();
        let scope = GraphScope::unchecked(tenant.clone(), "s");
        let files = [
            store_file("a.md", "A v2"),
            store_file("b.md", "B v2 edited"),
            store_file("c.md", "C"),
            store_file("d.md", "D"),
        ];

        // A native read of a Graphiti-only scope refuses instead of copying nothing.
        let refusal = read_neo4j(&cypher, &scope).await.err().unwrap().to_string();
        assert!(refusal.contains("--from graphiti"), "{refusal}");

        let plain = read_graphiti(
            &cypher,
            &scope,
            &files,
            &GraphitiOptions {
                space: "space".into(),
                keep_embeddings: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(plain.edited, vec!["b.md"]);
        assert_eq!(plain.not_ingested, vec!["c.md"]);
        assert_eq!(plain.redacted, 1);
        assert_eq!(plain.committed, 0);
        let files_copied: Vec<&str> = plain.set.memories.iter().map(|m| m.file.as_str()).collect();
        assert_eq!(files_copied, vec!["a.md", "d.md"]);
        assert!(plain.set.memories.iter().all(|m| m.sha.is_none()));
        assert!(plain.set.facts.iter().all(|f| f.embedding.is_none()));
        assert!(plain.set.triples.is_empty());
        let facts: Vec<(&str, &str, Option<i64>)> = plain
            .set
            .facts
            .iter()
            .map(|f| (f.memory_file.as_str(), f.text.as_str(), f.valid_until))
            .collect();
        assert_eq!(facts.len(), 4, "{facts:?}");
        assert!(facts.contains(&("a.md", "gateway resolves via unbound", None)));
        assert!(facts.contains(&("a.md", "gateway used bind", Some(1_767_225_600))));
        assert!(facts.contains(&("d.md", "d fact", None)));
        assert!(!format!("{facts:?}").contains("sk-proj-"));
        assert!(!format!("{facts:?}").contains("old fact"));
        assert!(!format!("{facts:?}").contains("foreign"));
        let resolves = plain
            .set
            .facts
            .iter()
            .find(|f| f.text == "gateway resolves via unbound")
            .unwrap();
        assert_eq!(resolves.subject.as_deref(), Some("Gateway"));
        assert_eq!(resolves.object.as_deref(), Some("Unbound"));
        assert_eq!(resolves.legacy_name.as_deref(), Some("RESOLVES_VIA"));

        let kept = read_graphiti(
            &cypher,
            &scope,
            &files,
            &GraphitiOptions {
                space: "space".into(),
                keep_embeddings: true,
            },
        )
        .await
        .unwrap();
        // a.md has a redacted fact without a vector: left for re-extraction. d.md is
        // complete: committed with the sync's own key.
        assert_eq!(kept.committed, 1);
        let a = kept.set.memories.iter().find(|m| m.file == "a.md").unwrap();
        let d = kept.set.memories.iter().find(|m| m.file == "d.md").unwrap();
        assert!(a.sha.is_none());
        assert_eq!(
            d.sha.as_deref(),
            Some(memory_sha("space", "name of d.md", "desc", "D").as_str())
        );
        assert_eq!(d.triple_version, Some(2));
        let resolves = kept
            .set
            .facts
            .iter()
            .find(|f| f.text == "gateway resolves via unbound")
            .unwrap();
        assert_eq!(resolves.embedding.as_deref(), Some(&[1.0f32, 0.0][..]));

        // graphiti -> neo4j on the same server: the labels are disjoint.
        let neo = graph(&cypher);
        neo.import(&scope, &kept.set).await.unwrap();
        let copied = read_neo4j(&cypher, &scope).await.unwrap();
        assert_eq!(copied.manifest(), kept.set.manifest());
        assert!(
            neo.memory_is_current(&scope, "d.md", d.sha.as_deref().unwrap(), "space")
                .await
                .unwrap()
        );
        let after = cypher
            .rows(source_shape, serde_json::json!({ "t": tenant }))
            .await
            .unwrap();
        assert_eq!(before, after, "the Graphiti source was written");
        clean(&cypher, &tenant).await;
        clean_groups(&cypher, &tenant).await;
    }
}
