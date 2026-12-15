//! CLI — wires the spec cycle to the operator (PRD §7, build-order step 7).
//!
//! Commands:
//!   run            run one spec cycle (NL → signed PR, blocked on sign-off)
//!   feedback       fold a human NL note into the spec (v→v+1) and re-run the cycle
//!   maintainer-add register a pre-approved human signer (the trust allowlist)
//!   signoff        a maintainer signs off; on N-of-M the gate opens and the PR merges
//!   verify         check an artifact against the OpenFab profile (signatures + acceptance)
//!   reputation     project reputation from the signed attestations
//!   list           show runs in a repo

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::core::provenance::Attestation;
use crate::core::reputation;
use crate::core::spec::Spec;
use crate::core::trust::Policy;
use crate::ops;
use crate::runstate;
use crate::spec_cycle::RunMode;

#[derive(Parser)]
#[command(
    name = "openfab",
    version,
    about = "OpenFab — natural language in, trustworthy software out"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one spec cycle: dispatch to the base, verify, sign, commit, open a PR.
    Run {
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "claude")]
        base: String,
        #[arg(long, default_value = "local")]
        forge: String,
        /// Name for a local forge (lets the demo run two "forges": github-local, forgejo-local).
        #[arg(long)]
        forge_name: Option<String>,
        /// Human-approval gate: solo (self-approve) | team (2-of-2) | crowd | none.
        #[arg(long, default_value = "team")]
        gate: String,
        /// Fast iterate: generate + run acceptance only, NO sign/gate/PR (un-attested draft).
        #[arg(long)]
        draft: bool,
        /// If the chosen base's native runtime is down, allow OpenFab's LLM bridge to stand in.
        #[arg(long)]
        allow_bridged: bool,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Natural language in → the LLM authors the spec (incl. acceptance) → build it.
    Build {
        /// What to build, in plain English.
        intent: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "claude")]
        base: String,
        #[arg(long, default_value = "local")]
        forge: String,
        #[arg(long)]
        forge_name: Option<String>,
        #[arg(long, default_value = "solo")]
        gate: String,
        /// Fast iterate: generate + run acceptance only, NO sign/gate/PR (un-attested draft).
        #[arg(long)]
        draft: bool,
        /// If the chosen base's native runtime is down, allow OpenFab's LLM bridge to stand in.
        #[arg(long)]
        allow_bridged: bool,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Fold human feedback into the spec (v→v+1) and re-run the cycle.
    Feedback {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run: String,
        #[arg(long)]
        note: String,
        /// Optional new acceptance criterion: "id=<id>,check=<shell>".
        #[arg(long)]
        add_check: Option<String>,
        #[arg(long, default_value = "claude")]
        base: String,
        /// If the chosen base's native runtime is down, allow OpenFab's LLM bridge to stand in.
        #[arg(long)]
        allow_bridged: bool,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Register a pre-approved maintainer (adds them to the sign-off allowlist).
    MaintainerAdd {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        name: String,
    },
    /// Sign off a run as a maintainer. On N-of-M the gate opens and the PR merges.
    Signoff {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run: String,
        #[arg(long = "as")]
        as_name: String,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Promote a passing draft to a signed, gated release (the explicit trust checkpoint).
    Promote {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run: String,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Verify an artifact against the OpenFab profile (signatures + acceptance + sign-off).
    Verify {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run: String,
    },
    /// Forge-agnostic verify: reproduce straight from a committed attestation file against
    /// the working tree — no `.openfab/` run-state needed (clone from any forge, verify offline).
    VerifyFile {
        /// Repo / working tree holding the generated source (default: current dir).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Path to the committed attestation, e.g. provenance/<spec>-vN.att.json
        #[arg(long)]
        att: PathBuf,
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Also EXECUTE the embedded acceptance checks (they run as your user via
        /// `bash -c`). A valid signature proves a check is the one that was signed,
        /// NOT that it is safe to run — opt in only for artifacts whose producer you
        /// trust, ideally inside a container/VM. Default: verify signatures + digests
        /// only and report the producer's acceptance_passed as a self-report.
        #[arg(long)]
        run_checks: bool,
        /// A commit's `Assisted-by:` trailer line to cross-check against the
        /// attestation's agent.id/agent.tools (repeatable). When given, a
        /// disagreeing trailer FAILS verification (spec rev 0.1.5).
        #[arg(long = "trailer")]
        trailer: Vec<String>,
        /// A trusted fab did:key (repeatable). MUST be obtained OUT OF BAND — never by
        /// reading this same clone, which only proves the clone agrees with itself
        /// (issue #56). When this or --trusted-maintainer or --allowlist is given,
        /// verification fails unless the attestation's fab signer is on the list.
        #[arg(long = "trusted-fab")]
        trusted_fab: Vec<String>,
        /// A trusted maintainer did:key (repeatable), same out-of-band requirement as
        /// --trusted-fab. Only sign-offs by a listed DID are reported as trusted.
        #[arg(long = "trusted-maintainer")]
        trusted_maintainer: Vec<String>,
        /// JSON file `{"fab": ["did:key:..."], "maintainers": ["did:key:..."]}`, merged
        /// with --trusted-fab / --trusted-maintainer.
        #[arg(long)]
        allowlist: Option<PathBuf>,
    },
    /// Attest EXISTING files (no generation): sign + gate code your own AI factory already
    /// produced. Reads the files under the spec's target_dir, runs the acceptance contract,
    /// and writes a signed attestation — same proof as a full run (see ENTERPRISE_QUICKSTART).
    Attest {
        /// Spec YAML describing the software + acceptance checks the existing files must pass.
        #[arg(long)]
        spec: PathBuf,
        /// Repo / working tree holding the existing (committed) files.
        #[arg(long)]
        repo: PathBuf,
        /// Human-approval gate: solo (self-approve) | team (2-of-2) | crowd | none.
        #[arg(long, default_value = "solo")]
        gate: String,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
    /// Project reputation from the signed attestations in a repo.
    Reputation {
        #[arg(long)]
        repo: PathBuf,
    },
    /// List runs in a repo.
    List {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Launch the OpenFab web UI + API (the end-to-end visual demo).
    Serve {
        /// Repo/workspace root the UI operates on (forges live under it).
        #[arg(long, default_value = "demo/.work/web")]
        repo: PathBuf,
        #[arg(long, default_value_t = 8787)]
        port: u16,
        #[arg(long)]
        policy: Option<PathBuf>,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Run {
            spec,
            repo,
            base,
            forge,
            forge_name,
            gate,
            draft,
            allow_bridged,
            policy,
        } => cmd_run(
            &spec,
            &repo,
            &base,
            &forge,
            forge_name,
            &gate,
            mode_of(draft),
            allow_bridged,
            policy.as_deref(),
            None,
        ),
        Cmd::Build {
            intent,
            repo,
            base,
            forge,
            forge_name,
            gate,
            draft,
            allow_bridged,
            policy,
        } => cmd_build(
            &intent,
            &repo,
            &base,
            &forge,
            forge_name,
            &gate,
            mode_of(draft),
            allow_bridged,
            policy.as_deref(),
        ),
        Cmd::Promote { repo, run, policy } => cmd_promote(&repo, &run, policy.as_deref()),
        Cmd::Feedback {
            repo,
            run,
            note,
            add_check,
            base,
            allow_bridged,
            policy,
        } => cmd_feedback(
            &repo,
            &run,
            &note,
            add_check.as_deref(),
            &base,
            allow_bridged,
            policy.as_deref(),
        ),
        Cmd::MaintainerAdd { repo, name } => cmd_maintainer_add(&repo, &name),
        Cmd::Signoff {
            repo,
            run,
            as_name,
            policy,
        } => cmd_signoff(&repo, &run, &as_name, policy.as_deref()),
        Cmd::Verify { repo, run } => cmd_verify(&repo, &run),
        Cmd::VerifyFile {
            repo,
            att,
            policy,
            run_checks,
            trailer,
            trusted_fab,
            trusted_maintainer,
            allowlist,
        } => {
            let allowlist =
                load_allowlist(&trusted_fab, &trusted_maintainer, allowlist.as_deref())?;
            cmd_verify_file(
                &repo,
                &att,
                policy.as_deref(),
                run_checks,
                &trailer,
                allowlist.as_ref(),
            )
        }
        Cmd::Attest {
            spec,
            repo,
            gate,
            policy,
        } => cmd_attest(&spec, &repo, &gate, policy.as_deref()),
        Cmd::Reputation { repo } => cmd_reputation(&repo),
        Cmd::List { repo } => cmd_list(&repo),
        Cmd::Serve { repo, port, policy } => {
            let repo = abs(&repo)?;
            std::fs::create_dir_all(&repo)?;
            crate::server::serve(repo, port, load_policy(policy.as_deref())?)
        }
    }
}

fn load_policy(path: Option<&Path>) -> Result<Policy> {
    match path {
        Some(p) => Policy::from_path(p),
        None => Ok(Policy::default()),
    }
}

fn mode_of(draft: bool) -> RunMode {
    if draft {
        RunMode::Draft
    } else {
        RunMode::Release
    }
}

fn cmd_attest(spec_path: &Path, repo: &Path, gate: &str, policy_path: Option<&Path>) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    let spec = Spec::from_path(spec_path)?;

    println!(
        "== OpenFab attest: spec={} gate={} (signing pre-existing files, no generation) ==",
        spec.spec_ref(),
        gate
    );
    let rec = ops::attest(&repo, spec, gate, &policy)?;
    let passed = rec.acceptance.iter().filter(|a| a.passed).count();
    println!(
        "  acceptance: {}/{} checks passed",
        passed,
        rec.acceptance.len()
    );
    println!("  run: {}  ({})", rec.run_id, rec.status);
    println!("  attestation: {}", rec.attestation_repo_path);
    if !rec.acceptance_passed {
        eprintln!("\nNote: machine acceptance did not pass — the gate stays blocked. (Honest failure, not a vacuous pass.)");
    } else if !rec.accepted {
        println!(
            "\nNext: collect sign-off(s) →  openfab signoff --repo {} --run {} --as <maintainer>",
            repo.display(),
            rec.run_id
        );
    }
    println!(
        "Verify anywhere:  openfab verify-file --repo {} --att {}",
        repo.display(),
        rec.attestation_repo_path
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_run(
    spec_path: &Path,
    repo: &Path,
    base_name: &str,
    forge_kind: &str,
    forge_name: Option<String>,
    gate: &str,
    mode: RunMode,
    allow_bridged: bool,
    policy_path: Option<&Path>,
    parent_run: Option<String>,
) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    let spec = Spec::from_path(spec_path)?;

    println!(
        "== OpenFab run: spec={} base={} forge={} gate={}{} ==",
        spec.spec_ref(),
        base_name,
        forge_kind,
        gate,
        if mode.is_draft() { " mode=draft" } else { "" }
    );
    let rec = ops::start_run(
        &repo,
        ops::RunRequest {
            spec,
            base: base_name.to_string(),
            forge_kind: forge_kind.to_string(),
            forge_name,
            parent_run,
            run_id: None,
            gate_mode: gate.to_string(),
            authored_by: None,
            mode,
            allow_bridged,
            base_model: None,
        },
        &policy,
    )?;
    if !rec.acceptance_passed {
        eprintln!("\nNote: machine acceptance did not pass — the gate will stay blocked. (Honest failure, not a vacuous pass.)");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_build(
    intent: &str,
    repo: &Path,
    base_name: &str,
    forge_kind: &str,
    forge_name: Option<String>,
    gate: &str,
    mode: RunMode,
    allow_bridged: bool,
    policy_path: Option<&Path>,
) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    println!(
        "== OpenFab build: the LLM authors the spec from your intent, then builds{} ==",
        if mode.is_draft() {
            " (draft · un-attested)"
        } else {
            ""
        }
    );
    let run_id = ops::reserve_intent_run_id(intent);
    ops::build(
        &repo,
        intent,
        run_id,
        base_name,
        forge_kind,
        forge_name,
        gate,
        mode,
        allow_bridged,
        None,
        None,
        &policy,
    )?;
    Ok(())
}

fn cmd_promote(repo: &Path, run: &str, policy_path: Option<&Path>) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    println!("== OpenFab promote: running the full trust ceremony on draft {run} ==");
    let release_run_id = ops::reserve_promote_run_id(&repo, run)?;
    let out = ops::promote(&repo, run, release_run_id, &policy)?;
    println!(
        "✅ promoted draft {} → release {} (status: {}, accepted: {})",
        out.draft_run,
        out.release_run,
        out.status,
        yn(out.accepted)
    );
    if !out.accepted {
        println!(
            "Next: openfab signoff --repo <repo> --run {} --as <maintainer>",
            out.release_run
        );
    }
    Ok(())
}

fn cmd_feedback(
    repo: &Path,
    run: &str,
    note: &str,
    _add_check: Option<&str>,
    base_name: &str,
    allow_bridged: bool,
    policy_path: Option<&Path>,
) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    println!("== OpenFab refine: re-authoring the spec from your feedback → v+1 ==");
    let run_id = ops::reserve_refine_run_id(&repo, run)?;
    ops::refine(
        &repo,
        run,
        note,
        run_id,
        base_name,
        RunMode::Release,
        allow_bridged,
        None,
        None,
        &policy,
    )?;
    Ok(())
}

fn cmd_maintainer_add(repo: &Path, name: &str) -> Result<()> {
    let repo = abs(repo)?;
    let (did, new) = runstate::add_maintainer(&repo, name)?;
    println!(
        "maintainer '{name}' {} — {}",
        if new {
            "registered"
        } else {
            "already registered"
        },
        did
    );
    Ok(())
}

fn cmd_signoff(repo: &Path, run: &str, as_name: &str, policy_path: Option<&Path>) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    let out = ops::signoff(&repo, run, as_name, &policy)?;
    println!("✍️  {as_name} ({}) signed off", short(&out.signer_did));
    for s in &out.satisfied {
        println!("  ✓ {s}");
    }
    for b in &out.blocking {
        println!("  ⛔ {b}");
    }
    if out.merged {
        println!("🛡️  gate ACCEPTED → merged into main ✅");
    } else if out.accepted {
        println!("🛡️  gate ACCEPTED — merge the PR on the forge.");
    } else {
        println!("🛡️  gate still BLOCKED — needs more sign-off.");
    }
    Ok(())
}

/// Merge `--trusted-fab`/`--trusted-maintainer` with an optional `--allowlist` JSON
/// file into one `SignerAllowlist`. Returns `None` when nothing was given at all —
/// that is the "signers not checked" case, distinct from an allowlist that was given
/// but happens to be empty (which still counts as checked; see `reproduce_with_mode`).
fn load_allowlist(
    trusted_fab: &[String],
    trusted_maintainer: &[String],
    allowlist_path: Option<&Path>,
) -> Result<Option<ops::SignerAllowlist>> {
    let mut list = ops::SignerAllowlist {
        fab: trusted_fab.to_vec(),
        maintainers: trusted_maintainer.to_vec(),
    };
    let file_given = allowlist_path.is_some();
    if let Some(p) = allowlist_path {
        let text = std::fs::read_to_string(p)
            .map_err(|e| anyhow::anyhow!("read allowlist {}: {e}", p.display()))?;
        let from_file: ops::SignerAllowlist = serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("parse allowlist {}: {e}", p.display()))?;
        list.fab.extend(from_file.fab);
        list.maintainers.extend(from_file.maintainers);
    }
    if list.is_empty() && !file_given {
        return Ok(None);
    }
    Ok(Some(list))
}

fn cmd_verify_file(
    repo: &Path,
    att: &Path,
    policy_path: Option<&Path>,
    run_checks: bool,
    trailers: &[String],
    allowlist: Option<&ops::SignerAllowlist>,
) -> Result<()> {
    let repo = abs(repo)?;
    let policy = load_policy(policy_path)?;
    let out = ops::reproduce_from_file(&repo, att, &policy, run_checks, allowlist)?;
    println!("== openfab verify-file: {} ==", out.run_id);
    if !trailers.is_empty() {
        // A trailer, once given, MUST be compared (F8, spec rev 0.1.5).
        let text = std::fs::read_to_string(att)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", att.display()))?;
        let parsed = Attestation::from_json(&text)?;
        crate::core::provenance::check_assisted_by(&parsed.statement.predicate.agent, trailers)?;
        println!("  Assisted-by trailer(s): match the attestation ({} line(s))", trailers.len());
    }
    println!(
        "  signatures valid: {}    source bit-identical: {} ({} files)",
        yn(out.signature_valid),
        yn(out.source_identical),
        out.files_checked
    );
    if out.signature_valid {
        println!("  fab signer DID(s): {}", out.verified_fab_dids.join(", "));
        if !out.verified_signoff_dids.is_empty() {
            println!("  sign-off DID(s): {}", out.verified_signoff_dids.join(", "));
        }
    }
    for c in &out.checks {
        println!(
            "  [{}] {} — `{}`",
            if c.passed { "PASS" } else { "FAIL" },
            c.id,
            c.check
        );
    }
    if !out.signature_valid || !out.source_identical {
        bail!("verification FAILED (signature or digest mismatch)");
    }
    if out.signers_checked && !out.fab_trusted {
        bail!(
            "verification FAILED: fab signer DID(s) [{}] are not on the trusted allowlist \
             (--trusted-fab / --allowlist)",
            out.verified_fab_dids.join(", ")
        );
    }
    if out.signers_checked {
        println!(
            "  trusted sign-off(s): {}/{} ({})",
            out.trusted_signoff_dids.len(),
            out.verified_signoff_dids.len(),
            if out.trusted_signoff_dids.is_empty() {
                "none".to_string()
            } else {
                out.trusted_signoff_dids.join(", ")
            }
        );
    }
    if !out.checks_executed {
        println!(
            "  producer self-report: acceptance_passed = {} (NOT re-executed here)",
            out.producer_acceptance_passed
        );
        if out.signers_checked {
            println!("✅ verified: fab signer is on the trusted allowlist, source bit-identical.");
        } else {
            println!(
                "⚠️  attest-only: signatures self-consistent, signers NOT checked — no \
                 --trusted-fab/--trusted-maintainer/--allowlist given. The did:key inside this \
                 file proves nothing about who holds it; obtain a trusted DID out of band."
            );
        }
        println!("   To also re-execute the embedded acceptance contract in YOUR environment,");
        println!("   re-run with --run-checks (checks run as your user; a valid signature does");
        println!("   NOT make a check safe to run — prefer a container/VM for foreign artifacts).");
        return Ok(());
    }
    if out.checks.is_empty() {
        println!(
            "  (no acceptance checks embedded — pre-v0.2 attestation; integrity+authenticity only)"
        );
    }
    if !out.reproducible {
        bail!("NOT reproducible (signature / digest / acceptance mismatch, no embedded checks, or signer not on the trusted allowlist)");
    }
    if out.signers_checked {
        println!("✅ reproducible: fab signer trusted, signature valid, source bit-identical, contract re-passed.");
    } else {
        println!(
            "⚠️  contract re-passed, source bit-identical, no run-state needed — but signers \
             were NOT checked (no --trusted-fab/--trusted-maintainer/--allowlist given). Do \
             NOT treat this as verified authenticity."
        );
    }
    Ok(())
}

fn cmd_verify(repo: &Path, run: &str) -> Result<()> {
    let repo = abs(repo)?;
    let out = ops::verify(&repo, run)?;
    println!("== openfab verify: {} ==", out.spec_ref);
    for c in &out.checks {
        println!(
            "  [{}] {} — {}",
            if c.passed { "PASS" } else { "FAIL" },
            c.id,
            c.detail
        );
    }
    println!(
        "\nConformance: {} (mode: attest-only — acceptance is the producer's self-report)    Trust gate: {}    Merged: {}",
        yn(out.conformant),
        yn(out.accepted),
        yn(out.merged)
    );
    if !out.conformant {
        bail!("artifact is NOT conformant to the OpenFab profile");
    }
    println!(
        "✅ verify passed: signatures valid, attribution recorded, acceptance claimed + sign-off present."
    );
    println!("   (to re-execute the acceptance contract, use `openfab reproduce` / `verify-file --run-checks`)");
    Ok(())
}

fn cmd_reputation(repo: &Path) -> Result<()> {
    let repo = abs(repo)?;
    let mut atts = vec![];
    for rec in runstate::list_runs(&repo)? {
        if let Ok(text) = std::fs::read_to_string(rec.attestation_path(&repo)) {
            if let Ok(att) = Attestation::from_json(&text) {
                atts.push(att);
            }
        }
    }
    let table = reputation::compute(&atts);
    println!(
        "== OpenFab reputation (projected from {} attestation(s)) ==",
        atts.len()
    );
    println!(
        "{:<34} {:>8} {:>9} {:>7} {:>9}",
        "DID", "authored", "accepted", "rate", "signoffs"
    );
    for (did, stat) in &table {
        println!(
            "{:<34} {:>8} {:>9} {:>6.0}% {:>9}",
            short(did),
            stat.authored,
            stat.accepted,
            stat.acceptance_rate() * 100.0,
            stat.signoffs_given
        );
    }
    Ok(())
}

fn cmd_list(repo: &Path) -> Result<()> {
    let repo = abs(repo)?;
    let runs = runstate::list_runs(&repo)?;
    println!("== OpenFab runs in {} ==", repo.display());
    for r in &runs {
        println!(
            "{:<40} spec={:<22} base={:<10} accepted={} merged={}",
            r.run_id,
            r.spec_ref,
            r.base_name,
            yn(r.accepted),
            yn(r.merged)
        );
    }
    if runs.is_empty() {
        println!("(none)");
    }
    Ok(())
}

fn abs(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

fn short(did: &str) -> String {
    if did.len() > 24 {
        format!("{}…{}", &did[..16], &did[did.len() - 4..])
    } else {
        did.to_string()
    }
}

fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}
