//! Copy one store's graph between add-ons, never writing to the source.
//!
//!   engram-graph-copy --from graphiti|neo4j|sqlite --to neo4j|sqlite --slug S
//!                     [--tenant T] [--config PATH] [--from-db PATH] [--to-db PATH]
//!                     [--keep-embeddings] [--allow-empty] [--dry-run] [--json]
//!
//! * `sqlite` is the graph file (`<engram home>/index/graph.db`, or `--from-db` /
//!   `--to-db`). A source file is opened read-only and must exist.
//! * `neo4j` is engram's native model in the Neo4j `engram.yaml` names (the
//!   `graph.neo4j_*` keys and `graph/.env`). Writing to it needs a build with the
//!   `neo4j` feature; reading does not.
//! * `graphiti` is the same Neo4j read as a Graphiti graph: store-driven (only the
//!   files of the store whose current bytes an episode ingested are copied; edited
//!   and never-ingested files are skipped and listed), facts only, Graphiti's
//!   embeddings only with `--keep-embeddings`. See `engram_graph::copy`.
//!
//! The destination's scope is REPLACED. The copy is then read back from the
//! destination and its manifest (four counts and a digest of every row) must equal
//! the source's, or the command fails. It also fails on an empty source (unless
//! `--allow-empty`), on a native read of a scope that is really a Graphiti graph,
//! and when the two ends are the same graph.
//!
//! Exit status: 0 copied (or dry run), 1 refused or failed.

use clap::{Parser, ValueEnum};
use engram_graph::copy::{CopySet, GraphitiOptions, Manifest, StoreFile};
use engram_graph::neo4j::CypherHttp;
use engram_graph::sqlite::SqliteGraph;
use engram_tenant::GraphScope;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Source {
    Graphiti,
    Neo4j,
    Sqlite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Destination {
    Neo4j,
    Sqlite,
}

#[derive(Parser)]
#[command(about = "Copy one store's graph between add-ons, never writing to the source")]
struct Args {
    #[arg(long, value_enum)]
    from: Source,
    #[arg(long, value_enum)]
    to: Destination,
    /// The store. Required: a copy names its store, it is never derived.
    #[arg(long, allow_hyphen_values = true)]
    slug: Option<String>,
    #[arg(long, env = "ENGRAM_TENANT")]
    tenant: Option<String>,
    #[arg(long, env = "ENGRAM_CONFIG")]
    config: Option<PathBuf>,
    /// Source graph file for `--from sqlite` (default: <engram home>/index/graph.db).
    #[arg(long)]
    from_db: Option<PathBuf>,
    /// Destination graph file for `--to sqlite` (default: <engram home>/index/graph.db).
    #[arg(long)]
    to_db: Option<PathBuf>,
    /// `--from graphiti`: carry Graphiti's fact embeddings. Only when Graphiti's
    /// embedder is the model `embed:` names; otherwise facts are copied without
    /// vectors and the native sync re-extracts their memories.
    #[arg(long)]
    keep_embeddings: bool,
    /// Copy an empty source (and so empty the destination's scope).
    #[arg(long)]
    allow_empty: bool,
    /// Read and print the manifest; write nothing.
    #[arg(long)]
    dry_run: bool,
    /// One JSON object on stdout instead of text.
    #[arg(long)]
    json: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let json = args.json;
    match run(args).await {
        Ok(report) => {
            if json {
                println!("{report}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("engram-graph-copy: {error}");
            ExitCode::FAILURE
        }
    }
}

/// What a graphiti read left out, for the report.
#[derive(Default, serde::Serialize)]
struct Skipped {
    edited: Vec<String>,
    not_ingested: Vec<String>,
}

fn name_of_source(source: Source) -> &'static str {
    match source {
        Source::Graphiti => "graphiti",
        Source::Neo4j => "neo4j",
        Source::Sqlite => "sqlite",
    }
}

fn name_of_destination(destination: Destination) -> &'static str {
    match destination {
        Destination::Neo4j => "neo4j",
        Destination::Sqlite => "sqlite",
    }
}

fn say(json: bool, line: impl AsRef<str>) {
    if !json {
        println!("{}", line.as_ref());
    }
}

fn describe(manifest: &Manifest) -> String {
    format!(
        "{} memories, {} facts ({} embedded), {} triples, sha256 {}",
        manifest.memories,
        manifest.facts,
        manifest.facts_embedded,
        manifest.triples,
        manifest.sha256
    )
}

/// The two ends must be different graphs: the only same-kind pair is SQLite to
/// SQLite, and then the files must differ.
fn refuse_same_graph(
    from: Source,
    to: Destination,
    from_db: &Path,
    to_db: &Path,
) -> Result<(), String> {
    if from == Source::Neo4j && to == Destination::Neo4j {
        return Err("--from neo4j --to neo4j would write the source: copy through sqlite".into());
    }
    if from == Source::Sqlite && to == Destination::Sqlite {
        let same = match (from_db.canonicalize(), to_db.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => from_db == to_db,
        };
        if same {
            return Err(format!(
                "--from sqlite --to sqlite would write the source {}: name another --to-db",
                from_db.display()
            ));
        }
    }
    Ok(())
}

fn neo4j_reader(config: &engram_config::Config) -> Result<CypherHttp, String> {
    let creds = config.graph.credentials();
    if creds.password.is_empty() {
        return Err(
            "no Neo4j password: set NEO4J_PASSWORD, graph.neo4j_password, or graph/.env".into(),
        );
    }
    // No deadline: a large read is allowed to take as long as it takes.
    CypherHttp::from_credentials(&creds, None).map_err(|error| error.to_string())
}

/// The store's files as they are on disk now, for a store-driven Graphiti read.
fn store_files(dir: &Path) -> Result<Vec<StoreFile>, String> {
    if !dir.is_dir() {
        return Err(format!("no store directory {}", dir.display()));
    }
    let memories = engram_store::load(dir).map_err(|error| error.to_string())?;
    memories
        .into_iter()
        .map(|memory| {
            let bytes = std::fs::read(dir.join(&memory.file))
                .map_err(|error| format!("{}: {error}", memory.file))?;
            Ok(StoreFile {
                file: memory.file,
                bytes,
                name: memory.name,
                description: memory.description,
                body: memory.body,
                source_mtime: Some(memory.source_mtime),
            })
        })
        .collect()
}

#[cfg(feature = "neo4j")]
async fn write_neo4j(
    config: &engram_config::Config,
    scope: &GraphScope,
    set: &CopySet,
) -> Result<CopySet, String> {
    let graph =
        engram_graph::neo4j_native::Neo4jGraph::open(config).map_err(|error| error.to_string())?;
    graph
        .import(scope, set)
        .await
        .map_err(|error| error.to_string())?;
    engram_graph::copy::read_neo4j(&neo4j_reader(config)?, scope)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(not(feature = "neo4j"))]
async fn write_neo4j(
    _config: &engram_config::Config,
    _scope: &GraphScope,
    _set: &CopySet,
) -> Result<CopySet, String> {
    Err(NEO4J_NOT_BUILT.into())
}

const NEO4J_NOT_BUILT: &str = "--to neo4j needs the neo4j add-on, which is not built into \
     this engram: rebuild with the `neo4j` feature (install.sh builds it when neo4j is selected)";

async fn run(args: Args) -> Result<String, String> {
    let Some(requested_slug) = args.slug.as_deref() else {
        return Err("--slug is required: a copy names the store it copies".into());
    };
    if args.to == Destination::Neo4j && !cfg!(feature = "neo4j") {
        return Err(NEO4J_NOT_BUILT.into());
    }
    if args.keep_embeddings && args.from != Source::Graphiti {
        return Err("--keep-embeddings applies to --from graphiti only".into());
    }
    let config_path = engram_paths::config_path(args.config.clone());
    let engram_tenant::Resolved {
        config,
        tenant,
        slug,
    } = engram_tenant::resolve_for_cli(
        &config_path,
        args.tenant.as_deref(),
        Some(requested_slug),
        engram_tenant::Derive::Environment,
    )?;
    let scope = tenant
        .graph_scope(&slug)
        .map_err(|error| error.to_string())?;
    let default_db = engram_paths::graph_db_path(&config_path);
    let from_db = args.from_db.clone().unwrap_or_else(|| default_db.clone());
    let to_db = args.to_db.clone().unwrap_or(default_db);
    refuse_same_graph(args.from, args.to, &from_db, &to_db)?;

    let mut skipped = Skipped::default();
    let mut committed: Option<usize> = None;
    let mut redacted: Option<usize> = None;
    let source: CopySet = match args.from {
        Source::Sqlite => SqliteGraph::open_read_only(&from_db)
            .and_then(|graph| graph.export(&scope))
            .map_err(|error| error.to_string())?,
        Source::Neo4j => engram_graph::copy::read_neo4j(&neo4j_reader(&config)?, &scope)
            .await
            .map_err(|error| error.to_string())?,
        Source::Graphiti => {
            let files = store_files(&engram_paths::store_dir(&config_path, &slug))?;
            let read = engram_graph::copy::read_graphiti(
                &neo4j_reader(&config)?,
                &scope,
                &files,
                &GraphitiOptions {
                    space: config.embedding_space_id(),
                    keep_embeddings: args.keep_embeddings,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            skipped.edited = read.edited;
            skipped.not_ingested = read.not_ingested;
            committed = Some(read.committed);
            redacted = Some(read.redacted);
            read.set
        }
    }
    .normalized();
    let manifest = source.manifest();
    let (from, to) = (name_of_source(args.from), name_of_destination(args.to));
    say(
        args.json,
        format!(
            "{from} {}/{}: {}",
            scope.tenant(),
            scope.slug(),
            describe(&manifest)
        ),
    );
    if args.from == Source::Graphiti {
        say(
            args.json,
            format!(
                "graphiti: {} committed, {} to re-extract, {} fact(s) redacted; skipped {} \
                 edited and {} never-ingested file(s)",
                committed.unwrap_or_default(),
                manifest.memories - committed.unwrap_or_default(),
                redacted.unwrap_or_default(),
                skipped.edited.len(),
                skipped.not_ingested.len()
            ),
        );
        for file in &skipped.edited {
            say(
                args.json,
                format!("  skipped (edited since ingested): {file}"),
            );
        }
    }
    if manifest.memories == 0 && !args.allow_empty {
        return Err(format!(
            "the {from} source holds nothing for {}/{}: refusing to replace the destination \
             with an empty copy (pass --allow-empty to do it anyway)",
            scope.tenant(),
            scope.slug()
        ));
    }

    let mut report = serde_json::json!({
        "from": from,
        "to": to,
        "tenant": scope.tenant(),
        "slug": scope.slug(),
        "source": manifest,
        "dry_run": args.dry_run,
    });
    if args.from == Source::Graphiti {
        report["skipped"] = serde_json::json!(skipped);
        report["committed"] = serde_json::json!(committed);
        report["redacted"] = serde_json::json!(redacted);
    }
    if args.dry_run {
        say(args.json, "dry run: nothing written");
        return Ok(report.to_string());
    }

    let written = match args.to {
        Destination::Sqlite => {
            let graph = SqliteGraph::open(&to_db).map_err(|error| error.to_string())?;
            graph
                .import(&scope, &source.memories, &source.facts, &source.triples)
                .map_err(|error| error.to_string())?;
            graph.export(&scope).map_err(|error| error.to_string())?
        }
        Destination::Neo4j => write_neo4j(&config, &scope, &source).await?,
    };
    let copied = written.manifest();
    let where_to = match args.to {
        Destination::Sqlite => format!("{to} {}", to_db.display()),
        Destination::Neo4j => to.to_string(),
    };
    say(args.json, format!("{where_to}: {}", describe(&copied)));
    report["destination"] = serde_json::json!(copied);
    if copied != manifest {
        return Err(format!(
            "the copy does not match its source: read {}, the destination holds {}",
            describe(&manifest),
            describe(&copied)
        ));
    }
    say(
        args.json,
        "verified: the destination's manifest equals the source's",
    );
    Ok(report.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_ends_must_be_different_graphs() {
        let (a, b) = (Path::new("/tmp/a.db"), Path::new("/tmp/b.db"));
        assert!(refuse_same_graph(Source::Neo4j, Destination::Neo4j, a, b).is_err());
        assert!(refuse_same_graph(Source::Sqlite, Destination::Sqlite, a, a).is_err());
        assert!(refuse_same_graph(Source::Sqlite, Destination::Sqlite, a, b).is_ok());
        // Graphiti's labels and the native ones are disjoint: the same server is fine.
        assert!(refuse_same_graph(Source::Graphiti, Destination::Neo4j, a, a).is_ok());
        assert!(refuse_same_graph(Source::Neo4j, Destination::Sqlite, a, a).is_ok());
    }
}
