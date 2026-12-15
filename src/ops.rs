//! Operations layer — the spec-cycle actions shared by the CLI and the web API, so the
//! two front-ends never duplicate the orchestration logic (R3). Each function returns
//! plain data; the CLI prints it, the server JSON-encodes it.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::adapters::registry;
use crate::adapters::sandbox;
use crate::core::identity::Identity;
use crate::core::provenance::Attestation;
use crate::core::spec::{Acceptance, Spec};
use crate::core::trust::{self, Policy, TrustInput};
use crate::core::{conformance, sha256_hex};
use crate::ports::forge::Trailers;
use crate::runstate::{self, RunRecord};
use crate::spec_cycle::{self, CycleConfig, RunMode};

/// Inputs to start a run (from the CLI or the web form).
pub struct RunRequest {
    pub spec: Spec,
    pub base: String,
    pub forge_kind: String,
    pub forge_name: Option<String>,
    pub parent_run: Option<String>,
    pub run_id: Option<String>,
    /// Human-approval gate mode: "solo" | "team" | "crowd" | "none".
    pub gate_mode: String,
    /// "provider · model" when the spec was LLM-authored (shown in the timeline).
    pub authored_by: Option<String>,
    /// Draft (fast, un-attested) vs Release (full ceremony). Defaults to Release.
    pub mode: RunMode,
    /// When a framework base's native runtime is unreachable, permit OpenFab's LLM bridge
    /// to stand in (explicit opt-in only — otherwise the run refuses, R14).
    pub allow_bridged: bool,
    /// Optional per-run model override for the BASE's code generation (native dispatch
    /// payload + the bridged path). `None` → the base's own default.
    pub base_model: Option<String>,
}

/// Author a spec from a natural-language intent using the LLM (the Base). The user only
/// supplies the intent; the model derives the acceptance criteria, language, assumptions,
/// and open questions. The human then reviews/edits before building (the spec-time intent
/// check). Returns the drafted Spec plus (model, provider) for the record.
pub fn author_spec(intent: &str, author_model: Option<&str>) -> Result<(Spec, String, String)> {
    if intent.trim().len() < 4 {
        bail!("describe what you want to build");
    }
    let (a, model, provider) = crate::adapters::llm_backend::author_spec(intent, author_model)?;
    let spec = Spec {
        id: slug(intent),
        version: 1,
        intent: intent.trim().to_string(),
        context: vec![],
        acceptance: a
            .acceptance
            .into_iter()
            .map(|c| Acceptance {
                id: c.id,
                check: c.check,
                must_pass: true,
            })
            .collect(),
        assumptions: a.assumptions,
        open_questions: a.open_questions,
        human_signoff_required: true,
        target_dir: a.target_dir,
        language: Some(a.language),
    };
    spec.validate()
        .context("the LLM-authored spec was invalid")?;
    Ok((spec, model, provider))
}

/// One-shot: author a spec from NL intent (LLM) and build it. `run_id` is pre-reserved by
/// the caller so the web API can return immediately while the LLM authors in the background.
#[allow(clippy::too_many_arguments)]
pub fn build(
    repo: &Path,
    intent: &str,
    run_id: String,
    base: &str,
    forge_kind: &str,
    forge_name: Option<String>,
    gate_mode: &str,
    mode: RunMode,
    allow_bridged: bool,
    author_model: Option<&str>,
    base_model: Option<String>,
    policy: &Policy,
) -> Result<RunRecord> {
    let (spec, model, provider) = author_spec(intent, author_model)?;
    start_run(
        repo,
        RunRequest {
            spec,
            base: base.to_string(),
            forge_kind: forge_kind.to_string(),
            forge_name,
            parent_run: None,
            run_id: Some(run_id),
            gate_mode: gate_mode.to_string(),
            authored_by: Some(format!("{provider} · {model}")),
            mode,
            allow_bridged,
            base_model,
        },
        policy,
    )
}

/// Refine: fold the human's feedback into the intent, **re-author the spec (fresh
/// acceptance criteria)** so the new requirement is actually captured + tested, and
/// rebuild as v→v+1. This is why a refine genuinely changes the software (issue: a refine
/// that kept the old acceptance just rebuilt to the same contract).
#[allow(clippy::too_many_arguments)]
pub fn refine(
    repo: &Path,
    prior_run: &str,
    note: &str,
    run_id: String,
    base: &str,
    mode: RunMode,
    allow_bridged: bool,
    author_model: Option<&str>,
    base_model: Option<String>,
    policy: &Policy,
) -> Result<RunRecord> {
    let prior = runstate::load_run(repo, prior_run)?;
    let prior_spec = Spec::from_yaml(&runstate::load_run_spec_yaml(repo, prior_run)?)?;
    let combined = format!(
        "{}\n\nRevision requested by the human: {}",
        prior_spec.intent.trim(),
        note.trim()
    );
    let (mut spec, model, provider) = author_spec(&combined, author_model)?;
    spec.id = prior_spec.id.clone();
    spec.version = prior_spec.version + 1;
    spec.intent = combined;
    start_run(
        repo,
        RunRequest {
            spec,
            base: base.to_string(),
            forge_kind: effective_forge_kind(&prior),
            forge_name: Some(prior.forge_name.clone()),
            parent_run: Some(prior.run_id.clone()),
            run_id: Some(run_id),
            gate_mode: prior.gate_mode.clone(),
            authored_by: Some(format!(
                "{provider} · {model} (re-authored from your feedback)"
            )),
            mode,
            allow_bridged,
            base_model,
        },
        policy,
    )
}

/// Reserve a run id for a fresh NL build (no LLM call needed — derived from the intent).
pub fn reserve_intent_run_id(intent: &str) -> String {
    format!("{}-v1-{}", slug(intent), crate::core::timeutil::unix_now())
}

/// Reserve a run id for a refine of `prior_run` (next version of the same spec).
pub fn reserve_refine_run_id(repo: &Path, prior_run: &str) -> Result<String> {
    let prior_spec = Spec::from_yaml(&runstate::load_run_spec_yaml(repo, prior_run)?)?;
    Ok(format!(
        "{}-v{}-{}",
        prior_spec.id,
        prior_spec.version + 1,
        crate::core::timeutil::unix_now()
    ))
}

/// A short, file-system-safe id derived from the intent.
fn slug(intent: &str) -> String {
    let mut s: String = intent
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-');
    let short: String = s.chars().take(40).collect();
    let short = short.trim_matches('-').to_string();
    if short.is_empty() {
        "app".to_string()
    } else {
        short
    }
}

/// Reserve a run id before launching (so the web API can return immediately and poll).
pub fn reserve_run_id(spec: &Spec) -> String {
    format!(
        "{}-v{}-{}",
        spec.id,
        spec.version,
        crate::core::timeutil::unix_now()
    )
}

/// Run one full spec cycle (blocking). The server calls this on a background thread.
pub fn start_run(repo: &Path, req: RunRequest, policy: &Policy) -> Result<RunRecord> {
    let fab = Identity::load_or_create(&runstate::fab_identity_dir(repo), "fab")?;
    runstate::ensure_fab_allowlisted(repo, &fab.did())?;

    let forge = registry::build_forge(&req.forge_kind, req.forge_name.clone(), repo)?;
    forge.clone_repo(repo)?;
    // The attest base snapshots the existing files NOW — before run_cycle branches from the
    // root commit and cleans the worktree — then restores them on dispatch. Every other base
    // generates files, so it is built by the registry.
    let base: Box<dyn crate::ports::base::BasePort> = if req.base == "attest" {
        Box::new(crate::adapters::base_attest::AttestBase::capture(
            repo,
            &req.spec.target_dir,
            policy.clone(),
        )?)
    } else {
        registry::build_base(&req.base, policy, req.allow_bridged, req.base_model.clone())?
    };

    // The human-approval gate is a policy choice per run (solo / team / crowd / none).
    let gate_policy = policy.for_gate_mode(&req.gate_mode);
    std::fs::create_dir_all(runstate::openfab_dir(repo))?;
    std::fs::write(
        runstate::openfab_dir(repo).join("policy.effective.json"),
        gate_policy.to_json()?,
    )?;

    spec_cycle::run_cycle(CycleConfig {
        spec: &req.spec,
        base: base.as_ref(),
        forge: forge.as_ref(),
        fab: &fab,
        policy: &gate_policy,
        parent_run: req.parent_run,
        run_id: req.run_id,
        gate_mode: req.gate_mode.clone(),
        authored_by: req.authored_by.clone(),
        mode: req.mode,
    })
}

/// Attest **pre-existing** files (Path B in docs/ENTERPRISE_QUICKSTART.md): the code was
/// already produced — typically by the team's own AI agent factory — and they want the
/// signed proof. This drives the normal spec-cycle with the `attest` base, which reads the
/// files already on disk under the spec's `target_dir` instead of generating any. Acceptance,
/// signing, and the N-of-M gate are identical to any other run (R3 — one ceremony path).
pub fn attest(repo: &Path, spec: Spec, gate_mode: &str, policy: &Policy) -> Result<RunRecord> {
    start_run(
        repo,
        RunRequest {
            spec,
            base: "attest".to_string(),
            forge_kind: "local".to_string(),
            forge_name: None,
            parent_run: None,
            run_id: None,
            gate_mode: gate_mode.to_string(),
            authored_by: Some("attested (pre-existing files)".to_string()),
            mode: RunMode::Release,
            allow_bridged: false,
            base_model: None,
        },
        policy,
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct PromoteOutcome {
    pub draft_run: String,
    pub release_run: String,
    pub status: String,
    pub accepted: bool,
}

/// Reserve the release run id for promoting `draft_run` (so the web API can return it and
/// poll while the full ceremony runs in the background).
pub fn reserve_promote_run_id(repo: &Path, draft_run: &str) -> Result<String> {
    let spec = Spec::from_yaml(&runstate::load_run_spec_yaml(repo, draft_run)?)?;
    Ok(reserve_run_id(&spec))
}

/// Promote a passing **draft** to a signed, gated **release** — the explicit trust
/// checkpoint. The full ceremony runs ONCE here (re-generate under Release mode, sign
/// in-toto/SLSA + SBOM, open the gated PR), so the attestation covers exactly what ships.
/// Refuses a non-draft run or a draft whose acceptance failed — no vacuous promotion (R14).
pub fn promote(
    repo: &Path,
    draft_run: &str,
    release_run_id: String,
    policy: &Policy,
) -> Result<PromoteOutcome> {
    let draft = runstate::load_run(repo, draft_run)?;
    if draft.status != spec_cycle::DRAFT_STATUS {
        bail!(
            "run '{draft_run}' is not a draft (status: {}) — only drafts can be promoted",
            draft.status
        );
    }
    if !draft.acceptance_passed {
        bail!("draft '{draft_run}' did not pass acceptance — fix it and re-draft before promoting");
    }
    let spec = Spec::from_yaml(&runstate::load_run_spec_yaml(repo, draft_run)?)?;
    let rec = start_run(
        repo,
        RunRequest {
            spec,
            base: draft.base_name.clone(),
            forge_kind: effective_forge_kind(&draft),
            forge_name: Some(draft.forge_name.clone()),
            parent_run: Some(draft.run_id.clone()),
            run_id: Some(release_run_id),
            gate_mode: draft.gate_mode.clone(),
            authored_by: Some(format!("promoted from draft {}", draft.run_id)),
            mode: RunMode::Release,
            // A signed release must be built by the real base — never a bridged stand-in.
            allow_bridged: false,
            // Release uses the base's configured default model (the draft's per-run override
            // isn't persisted in the run record).
            base_model: None,
        },
        policy,
    )?;
    Ok(PromoteOutcome {
        draft_run: draft.run_id,
        release_run: rec.run_id,
        status: rec.status,
        accepted: rec.accepted,
    })
}

/// The forge adapter kind for a run, tolerant of records that predate `forge_kind`.
pub fn effective_forge_kind(rec: &RunRecord) -> String {
    if !rec.forge_kind.is_empty() {
        rec.forge_kind.clone()
    } else if rec.forge_name == "github" {
        "github".to_string()
    } else {
        "local".to_string()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SignoffOutcome {
    pub signer_name: String,
    pub signer_did: String,
    pub accepted: bool,
    pub merged: bool,
    pub status: String,
    pub satisfied: Vec<String>,
    pub blocking: Vec<String>,
}

/// A maintainer signs off; on N-of-M the gate opens and (for a local forge) the PR merges.
pub fn signoff(repo: &Path, run: &str, as_name: &str, policy: &Policy) -> Result<SignoffOutcome> {
    let mut rec = runstate::load_run(repo, run)?;
    let maint_dids = runstate::maintainer_dids(repo)?;
    let signer = runstate::load_maintainer_identity(repo, as_name)?;
    if !maint_dids.iter().any(|d| d == &signer.did()) {
        bail!("'{as_name}' is not a registered maintainer — register with maintainer-add first");
    }

    // Check out the run's branch FIRST (branch() may reset the working tree to clear a
    // stuck index), THEN read + modify + write the attestation, so the sign-off edit isn't
    // discarded before it's committed.
    let kind = effective_forge_kind(&rec);
    let forge = registry::build_forge(&kind, Some(rec.forge_name.clone()), repo)?;
    forge.branch(&rec.branch)?;

    let att_abs = rec.attestation_path(repo);
    let mut att = Attestation::from_json(&std::fs::read_to_string(&att_abs)?)?;
    att.add_signoff(&signer)?;
    std::fs::write(&att_abs, att.to_json()?)?;

    forge.commit(
        std::slice::from_ref(&att_abs),
        &format!("chore: record sign-off by {as_name}"),
        &Trailers::new().with("OpenFab-Signoff", &signer.did()),
    )?;

    let gate_policy = policy.for_gate_mode(&rec.gate_mode);
    let decision = trust::evaluate(
        &gate_policy,
        &TrustInput {
            att: &att,
            fab_allowlist: &runstate::fab_allowlist(repo)?,
            maintainer_allowlist: &maint_dids,
            base_name: &rec.base_name,
            acceptance_passed: rec.acceptance_passed,
        },
    );

    rec.accepted = decision.accepted;
    if decision.accepted && !rec.merged {
        // Local-instance forges (the offline demo path) merge here; a *live* remote
        // forge defers the merge to its own UI/API after the gate opens.
        if registry::is_local_instance(&kind) {
            local_merge(repo, &rec.branch)?;
            rec.merged = true;
            rec.status = "merged".to_string();
        } else {
            rec.status = "accepted".to_string();
        }
    } else if !decision.accepted {
        rec.status = "blocked".to_string();
    }

    let spec_yaml = runstate::load_run_spec_yaml(repo, run)?;
    let timeline = std::fs::read_to_string(runstate::run_dir(repo, run).join("timeline.md"))
        .unwrap_or_default();
    runstate::save_run(repo, &rec, &spec_yaml, &timeline)?;
    runstate::write_status(
        repo,
        &runstate::StatusFile {
            run_id: rec.run_id.clone(),
            spec_ref: rec.spec_ref.clone(),
            status: rec.status.clone(),
            step: "signoff".into(),
            updated: crate::core::timeutil::iso_now(),
            error: None,
        },
    );

    Ok(SignoffOutcome {
        signer_name: as_name.to_string(),
        signer_did: signer.did(),
        accepted: decision.accepted,
        merged: rec.merged,
        status: rec.status,
        satisfied: decision.satisfied,
        blocking: decision.blocking,
    })
}

/// Reject a run: the human declines to approve it (the PR is not merged). The branch +
/// its provenance stay in git as a record; the human can then refine (v→v+1) instead.
pub fn reject(repo: &Path, run: &str) -> Result<RunRecord> {
    let mut rec = runstate::load_run(repo, run)?;
    if rec.merged {
        bail!("run already merged — cannot reject");
    }
    rec.accepted = false;
    rec.status = "rejected".to_string();
    let spec_yaml = runstate::load_run_spec_yaml(repo, run)?;
    let timeline = std::fs::read_to_string(runstate::run_dir(repo, run).join("timeline.md"))
        .unwrap_or_default();
    runstate::save_run(repo, &rec, &spec_yaml, &timeline)?;
    runstate::write_status(
        repo,
        &runstate::StatusFile {
            run_id: rec.run_id.clone(),
            spec_ref: rec.spec_ref.clone(),
            status: "rejected".into(),
            step: "rejected".into(),
            updated: crate::core::timeutil::iso_now(),
            error: None,
        },
    );
    Ok(rec)
}

/// Merge a branch into main on the local-git forge (the demo's "merge the PR").
fn local_merge(repo: &Path, branch: &str) -> Result<()> {
    let run = |args: &[&str]| Command::new("git").args(args).current_dir(repo).output();
    let git = |args: &[&str]| -> Result<()> {
        let out = run(args)?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    };
    // Clear any half-finished merge/dirty index from a prior op so the checkout can't fail
    // with "you need to resolve your current index first".
    let _ = run(&["merge", "--abort"]);
    let _ = run(&["reset", "-q", "--hard"]);
    git(&["checkout", "-q", "main"])?;
    // `-X theirs`: two apps can touch the same path (e.g. both create app/index.html). main
    // is just an accumulation of released apps — each app's authoritative copy is its own
    // branch + provenance — so on a path collision the newly-released app wins. Never leave
    // a conflicted index: abort on any failure.
    let out = run(&[
        "merge",
        "--no-ff",
        "-X",
        "theirs",
        "-q",
        branch,
        "-m",
        &format!("merge {branch} (OpenFab gate accepted)"),
    ])?;
    if !out.status.success() {
        let _ = run(&["merge", "--abort"]);
        bail!(
            "merging {branch} into main failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyOutcome {
    pub spec_ref: String,
    pub conformant: bool,
    /// Which mode produced the verdict (rev 0.1.2 MUST; issue 44).
    pub mode: conformance::VerifyMode,
    pub accepted: bool,
    pub merged: bool,
    pub checks: Vec<conformance::CheckResult>,
}

/// Verify an artifact against the OpenFab profile (signatures + acceptance + sign-off).
pub fn verify(repo: &Path, run: &str) -> Result<VerifyOutcome> {
    let rec = runstate::load_run(repo, run)?;
    let spec = Spec::from_yaml(&runstate::load_run_spec_yaml(repo, run)?)?;
    let att = Attestation::from_json(&std::fs::read_to_string(rec.attestation_path(repo))?)
        .context("loading committed attestation")?;
    // Attest-only: this path reads the committed attestation and does NOT re-execute
    // the contract, so C12 stays unreachable and C11 is reported as the producer's
    // claim (issue 44). Re-execution lives in `reproduce`, with consent.
    let report = conformance::check(&att, spec.human_signoff_required, None);
    let decision = trust::evaluate(
        &Policy::default().for_gate_mode(&rec.gate_mode),
        &TrustInput {
            att: &att,
            fab_allowlist: &runstate::fab_allowlist(repo)?,
            maintainer_allowlist: &runstate::maintainer_dids(repo)?,
            base_name: &rec.base_name,
            acceptance_passed: rec.acceptance_passed,
        },
    );
    Ok(VerifyOutcome {
        spec_ref: rec.spec_ref,
        conformant: report.conformant,
        mode: report.mode,
        accepted: decision.accepted,
        merged: rec.merged,
        checks: report.checks,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecOutput {
    pub cmd: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run an ad-hoc command against a run's generated software, in the policy-gated sandbox
/// (same allow/deny rules as acceptance). Lets a human *try* the product before refining.
pub fn exec_in_run(repo: &Path, run: &str, cmd: &str, policy: &Policy) -> Result<ExecOutput> {
    if cmd.trim().is_empty() {
        bail!("empty command");
    }
    let rec = runstate::load_run(repo, run)?;
    // Ensure the run's source is in the working tree.
    let forge = registry::build_forge(
        &effective_forge_kind(&rec),
        Some(rec.forge_name.clone()),
        repo,
    )?;
    forge.branch(&rec.branch)?;
    let command = vec!["bash".to_string(), "-c".to_string(), cmd.to_string()];
    let exec = sandbox::exec_gated_timeout(policy, &command, repo, sandbox::TRY_TIMEOUT_SECS)?;
    Ok(ExecOutput {
        cmd: cmd.to_string(),
        exit_code: exec.exit_code,
        stdout: exec.stdout,
        stderr: exec.stderr,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ReproduceCheck {
    pub id: String,
    pub check: String,
    pub passed: bool,
    pub exit_code: i32,
}

/// Signer DIDs obtained OUT OF BAND (never read from the clone being verified — a
/// list read from the same clone only proves the clone agrees with itself, issue #56).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SignerAllowlist {
    #[serde(default)]
    pub fab: Vec<String>,
    #[serde(default)]
    pub maintainers: Vec<String>,
}

impl SignerAllowlist {
    pub fn is_empty(&self) -> bool {
        self.fab.is_empty() && self.maintainers.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReproduceOutcome {
    pub run_id: String,
    pub signature_valid: bool,
    /// Fab DID(s) whose signature verified (empty if `signature_valid` is false).
    pub verified_fab_dids: Vec<String>,
    /// Sign-off DID(s) whose signature verified.
    pub verified_signoff_dids: Vec<String>,
    /// Whether a trusted-signer allowlist was supplied at all (issue #56). False means
    /// the signature was only checked for self-consistency against its own embedded
    /// did:key — it does NOT mean the signer is who they claim to be.
    pub signers_checked: bool,
    /// True when `signers_checked` is false (self-consistency only, same as
    /// `signature_valid`), or when it is true AND a verified fab DID is on the
    /// allowlist. False whenever a checked list does not contain the fab signer.
    pub fab_trusted: bool,
    /// Verified sign-off DIDs that are also on the maintainer allowlist. Equal to
    /// `verified_signoff_dids` when `signers_checked` is false.
    pub trusted_signoff_dids: Vec<String>,
    pub source_identical: bool,
    /// Whether the embedded acceptance contract was EXECUTED in this verification.
    /// False = attest-only mode: signatures + digests were verified, and
    /// `producer_acceptance_passed` is the producer's self-report, not our result.
    pub checks_executed: bool,
    /// The `acceptance_passed` claim inside the signed predicate (producer self-report).
    pub producer_acceptance_passed: bool,
    pub all_acceptance_passed: bool,
    pub reproducible: bool,
    pub checks: Vec<ReproduceCheck>,
    pub files_checked: usize,
}

/// Independently reproduce a product: re-verify its signature, confirm the committed
/// source matches the signed digests bit-for-bit, and re-run every acceptance check in
/// the sandbox. This is the sovereign/air-gapped proof — "don't trust, verify".
pub fn reproduce(repo: &Path, run: &str, policy: &Policy) -> Result<ReproduceOutcome> {
    let rec = runstate::load_run(repo, run)?;
    // Check out the run's branch FIRST so the working tree holds exactly what was attested
    // (its source + provenance) — then read the attestation. Reading before the checkout
    // failed with "No such file or directory" when the tree was on another branch.
    let forge = registry::build_forge(
        &effective_forge_kind(&rec),
        Some(rec.forge_name.clone()),
        repo,
    )?;
    forge.branch(&rec.branch)?;
    let att = Attestation::from_json(&std::fs::read_to_string(rec.attestation_path(repo))?)?;
    reproduce_from_attestation(repo, &att, policy)
}

/// Forge-agnostic verification: reproduce **directly from a committed attestation file**,
/// against the current working tree — no `.openfab/` run-state required. This is the
/// "clone from any forge (or a tarball) and verify offline" path: signatures, file
/// digests, and the **embedded acceptance contract** all travel inside the attestation.
/// `allowlist`, when given, MUST come from somewhere other than this clone (issue #56) —
/// a list read out of the same clone only proves the clone agrees with itself.
pub fn reproduce_from_file(
    repo: &Path,
    att_path: &Path,
    policy: &Policy,
    execute_checks: bool,
    allowlist: Option<&SignerAllowlist>,
) -> Result<ReproduceOutcome> {
    let att = Attestation::from_json(&std::fs::read_to_string(att_path)?)
        .with_context(|| format!("reading attestation {}", att_path.display()))?;
    reproduce_with_mode(repo, &att, policy, execute_checks, allowlist)
}

/// The self-contained verification core. Everything it needs is inside `att`:
/// signatures (authenticity), generated digests (integrity), and the embedded acceptance
/// checks (conformance). Pre-v0.2 attestations without embedded checks verify
/// integrity+authenticity but report zero checks (conformance unverifiable from the file
/// alone — fall back to `reproduce(run)` which has the local spec).
pub fn reproduce_from_attestation(
    repo: &Path,
    att: &Attestation,
    policy: &Policy,
) -> Result<ReproduceOutcome> {
    // Local-run path: the user is re-verifying an artifact THEIR fab produced and
    // approved, in their own repo — executing the contract here is the point, and the
    // fab is implicitly trusted (it is the user's own, already allowlisted at build time).
    reproduce_with_mode(repo, att, policy, true, None)
}

/// Verification core with EXPLICIT execution consent. A signed check is producer
/// input: the signature proves it is the check that was signed, NOT that it is safe
/// to run. Default verification of a foreign artifact (`verify-file`) therefore stops
/// at signatures + digests and reports the producer's `acceptance_passed` as a
/// self-report; re-executing the contract is an explicit opt-in (`--run-checks`),
/// ideally inside a container/VM. (Predicate spec rev 0.1.2, "Verification".)
///
/// `allowlist` is the signer-trust gate (issue #56): `verify_signatures` only proves the
/// signatures are self-consistent with the did:keys carried INSIDE the attestation —
/// anyone can mint a fresh key and sign over it. Without an allowlist obtained out of
/// band, `fab_trusted` mirrors `signature_valid` and the caller MUST report that signers
/// were not checked, never that verification "passed".
pub fn reproduce_with_mode(
    repo: &Path,
    att: &Attestation,
    policy: &Policy,
    execute_checks: bool,
    allowlist: Option<&SignerAllowlist>,
) -> Result<ReproduceOutcome> {
    let verified = att.verify_signatures();
    let signature_valid = verified.is_ok();
    let (verified_fab_dids, verified_signoff_dids) = match &verified {
        Ok(v) => (v.fab.clone(), v.humans.clone()),
        Err(_) => (vec![], vec![]),
    };

    // Fail-closed: a non-empty allowlist is the only thing that makes a fab signer
    // "trusted" rather than merely self-consistent. An allowlist with an empty `fab`
    // list still counts as checked (R18 backstop) — nothing is ever implicitly trusted
    // once the caller opted into checking.
    let signers_checked = allowlist.is_some();
    let (fab_trusted, trusted_signoff_dids) = match allowlist {
        Some(list) => {
            let fab_trusted = signature_valid
                && verified_fab_dids.iter().any(|d| list.fab.contains(d));
            let trusted = verified_signoff_dids
                .iter()
                .filter(|d| list.maintainers.contains(*d))
                .cloned()
                .collect();
            (fab_trusted, trusted)
        }
        None => (signature_valid, verified_signoff_dids.clone()),
    };

    // Each generated file must hash-match its recorded digest (bit-identical source).
    let mut source_identical = true;
    let mut files_checked = 0;
    for g in &att.statement.predicate.generated {
        files_checked += 1;
        match std::fs::read(repo.join(&g.path)) {
            Ok(bytes) if sha256_hex(&bytes) == g.sha256 => {}
            _ => source_identical = false,
        }
    }

    // Re-run the frozen contract embedded in the attestation — only with consent.
    let mut checks = vec![];
    let mut all_passed = true;
    for a in att
        .statement
        .predicate
        .acceptance
        .iter()
        .filter(|_| execute_checks)
    {
        let cmd = vec!["bash".to_string(), "-c".to_string(), a.check.clone()];
        let exec = sandbox::exec_gated(policy, &cmd, repo)?;
        if a.must_pass && !exec.passed() {
            all_passed = false;
        }
        checks.push(ReproduceCheck {
            id: a.id.clone(),
            check: a.check.clone(),
            passed: exec.passed(),
            exit_code: exec.exit_code,
        });
    }

    Ok(ReproduceOutcome {
        run_id: att.statement.predicate.spec_ref.clone(),
        signature_valid,
        verified_fab_dids,
        verified_signoff_dids,
        signers_checked,
        fab_trusted,
        trusted_signoff_dids,
        source_identical,
        checks_executed: execute_checks,
        producer_acceptance_passed: att.statement.predicate.acceptance_passed,
        all_acceptance_passed: execute_checks && all_passed,
        // "reproducible" is only claimable when the contract actually ran here (R14:
        // no vacuous pass) — attest-only verification reports signatures + digests.
        // `!checks.is_empty()`: a pre-v0.2 attestation with zero embedded checks must
        // not be called reproducible just because an empty list vacuously "all passed"
        // (R14, found in GPT review of #56's fix).
        // Gated on `fab_trusted`, not `signature_valid`: a self-consistent signature
        // from an untrusted, freshly-minted key must never be called "reproducible"
        // once an allowlist was supplied (issue #56).
        reproducible: fab_trusted
            && source_identical
            && execute_checks
            && all_passed
            && !checks.is_empty(),
        checks,
        files_checked,
    })
}

/// List committed artifact contents for a run (attestation, SBOM, generated files, log).
#[derive(Debug, Clone, Serialize)]
pub struct ArtifactBundle {
    pub run: RunRecord,
    pub spec: serde_json::Value,
    pub attestation: serde_json::Value,
    pub sbom: serde_json::Value,
    pub files: Vec<ArtifactFile>,
    pub timeline: String,
    /// The generation prompt (local run-state, NOT in the signed attestation — the BOM keeps
    /// only its sha256). Shown in the UI so the author can inspect the exact prompt.
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactFile {
    pub path: String,
    pub contents: String,
    pub sha256: String,
    pub author: String,
}

pub fn artifacts(repo: &Path, run: &str) -> Result<ArtifactBundle> {
    let rec = runstate::load_run(repo, run)?;
    // Check out this run's branch so the working tree holds ITS source + provenance — not
    // whatever run was last active. Without this, opening an older app reads another app's
    // tree (or no attestation at all → a null-deref in the UI).
    if let Ok(forge) = registry::build_forge(
        &effective_forge_kind(&rec),
        Some(rec.forge_name.clone()),
        repo,
    ) {
        let _ = forge.branch(&rec.branch);
    }
    // A draft has no attestation/SBOM yet (the ceremony only runs on release). Degrade
    // gracefully so the spec, acceptance and timeline are still inspectable — clicking a
    // workflow step on a draft should show what it produced, not an empty placeholder.
    let att_text = std::fs::read_to_string(rec.attestation_path(repo)).ok();
    let (attestation, files) = match att_text.as_deref() {
        Some(text) => {
            let attestation: serde_json::Value = serde_json::from_str(text)?;
            let att = Attestation::from_json(text)?;
            let mut files = vec![];
            for g in &att.statement.predicate.generated {
                let contents = std::fs::read_to_string(repo.join(&g.path)).unwrap_or_default();
                files.push(ArtifactFile {
                    path: g.path.clone(),
                    contents,
                    sha256: g.sha256.clone(),
                    author: g.author.clone(),
                });
            }
            (attestation, files)
        }
        None => (serde_json::Value::Null, vec![]),
    };
    let sbom: serde_json::Value = std::fs::read_to_string(repo.join(&rec.sbom_repo_path))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::Value::Null);
    let timeline = std::fs::read_to_string(runstate::run_dir(repo, run).join("timeline.md"))
        .unwrap_or_default();
    let spec: serde_json::Value = serde_yaml::from_str(&runstate::load_run_spec_yaml(repo, run)?)
        .unwrap_or(serde_json::Value::Null);
    let prompt = std::fs::read_to_string(runstate::run_dir(repo, run).join("prompt.txt"))
        .unwrap_or_default();
    Ok(ArtifactBundle {
        run: rec,
        spec,
        attestation,
        sbom,
        files,
        timeline,
        prompt,
    })
}

// --- audit trail (the portable, third-party-verifiable git history) ---

#[derive(Debug, Clone, Serialize)]
pub struct AuditCommit {
    pub short: String,
    pub subject: String,
    pub author: String,
    pub date: String,
    pub refs: String,
    pub trailers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThirdPartyCmd {
    pub tool: String,
    pub purpose: String,
    pub cmd: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditTrail {
    pub run_id: String,
    pub forge_kind: String,
    pub branch: String,
    pub merged: bool,
    pub graph_ascii: String,
    pub commits: Vec<AuditCommit>,
    pub third_party: Vec<ThirdPartyCmd>,
    pub compliance_note: String,
}

fn git_out(repo: &Path, args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// The auditable git history for a run: the commit graph + each commit's provenance
/// trailers, plus the exact commands a third party uses to inspect/verify it *without*
/// OpenFab. This is the "trustworthy · reproducible · auditable" evidence, in standard,
/// portable formats (git + in-toto/SLSA JSON + SPDX) — viewable on any forge or git tool.
pub fn audit(repo: &Path, run: &str) -> Result<AuditTrail> {
    let rec = runstate::load_run(repo, run)?;
    let graph_ascii = git_out(
        repo,
        &["log", "--graph", "--oneline", "--decorate", "-n", "24"],
    );

    // One log call: metadata + trailers per commit, delimited by control chars.
    let fmt = "%x1eCOMMIT%x1f%h%x1f%s%x1f%an%x1f%ad%x1f%D%x1fTRAILERS%x1f%(trailers:only,unfold,separator=%x1f)";
    let raw = git_out(
        repo,
        &[
            "log",
            &rec.branch,
            "-n",
            "40",
            "--date=short",
            &format!("--pretty=format:{fmt}"),
        ],
    );
    let mut commits = vec![];
    for chunk in raw.split('\u{1e}') {
        let chunk = chunk.trim_start_matches("COMMIT\u{1f}");
        if chunk.trim().is_empty() {
            continue;
        }
        // Fields: [%h, %s, %an, %ad, %D, "TRAILERS", <trailer>, <trailer>, …]
        let parts: Vec<&str> = chunk.split('\u{1f}').collect();
        if parts.len() < 6 {
            continue;
        }
        let trailers = parts
            .iter()
            .skip(6)
            .filter_map(|t| {
                t.split_once(": ")
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            })
            .collect();
        commits.push(AuditCommit {
            short: parts[0].to_string(),
            subject: parts[1].to_string(),
            author: parts[2].to_string(),
            date: parts[3].to_string(),
            refs: parts[4].trim().to_string(),
            trailers,
        });
    }

    let repo_disp = repo.display();
    let att = &rec.attestation_repo_path;
    let sbom = &rec.sbom_repo_path;
    let third_party = vec![
        ThirdPartyCmd {
            tool: "git · gitk · VS Code Git Graph · GitHub/Gitea/Forgejo web UI".into(),
            purpose: "view the signed commit graph + provenance trailers (AI authorship, sign-offs, attestation hash)".into(),
            cmd: format!("git -C {repo_disp} log --graph --decorate --format=full"),
        },
        ThirdPartyCmd {
            tool: "jq · any JSON tool · in-toto / SLSA verifiers".into(),
            purpose: "read the in-toto/SLSA attestation (predicate openfab/generation)".into(),
            cmd: format!("jq . {repo_disp}/{att}"),
        },
        ThirdPartyCmd {
            tool: "SPDX tools · syft".into(),
            purpose: "inspect the SBOM (SPDX 2.3)".into(),
            cmd: format!("jq .files {repo_disp}/{sbom}"),
        },
        ThirdPartyCmd {
            tool: "cosign (Sigstore) — production verify path".into(),
            purpose: "verify the signature against a transparency log (v0.2 swap for did:key)".into(),
            cmd: format!("cosign verify-blob --bundle <bundle> {repo_disp}/{att}"),
        },
        ThirdPartyCmd {
            tool: "slsa-verifier — production verify path".into(),
            purpose: "verify SLSA provenance for the built artifact".into(),
            cmd: "slsa-verifier verify-artifact <artifact> --provenance-path <att>".into(),
        },
    ];

    Ok(AuditTrail {
        run_id: rec.run_id,
        forge_kind: rec.forge_kind,
        branch: rec.branch,
        merged: rec.merged,
        graph_ascii,
        commits,
        third_party,
        compliance_note: "Every action — the AI's authorship and each human sign-off — is a \
            signed git commit carrying in-toto/SLSA provenance trailers, and the merge is gated \
            on N-of-M human approval. The trail is portable (plain git + JSON, committed in-repo) \
            and verifiable by third-party tools on any forge — the kind of tamper-evident, \
            attributable provenance the EU Cyber Resilience Act (CRA) and SLSA expect."
            .into(),
    })
}

// --- app management (an "app" = a top-level spec + its refine versions) ---

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    /// The app id = the spec id (shared across a build and all its refines).
    pub id: String,
    pub intent: String,
    pub latest_run: String,
    pub status: String,
    pub versions: usize,
    pub base: String,
    pub forge: String,
    pub created: String,
}

/// List apps in a workspace, grouping a build and its refine versions (which share the
/// spec id) into one app. Newest first.
pub fn apps(repo: &Path) -> Result<Vec<AppInfo>> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<String, Vec<RunRecord>> = BTreeMap::new();
    for r in runstate::list_runs(repo)? {
        let id = r
            .spec_ref
            .split('#')
            .next()
            .unwrap_or(&r.spec_ref)
            .to_string();
        groups.entry(id).or_default().push(r);
    }
    let mut out = vec![];
    for (id, mut rs) in groups {
        rs.sort_by(|a, b| a.created.cmp(&b.created));
        let latest = rs.last().cloned().expect("group is non-empty");
        let intent = runstate::load_run_spec_yaml(repo, &latest.run_id)
            .ok()
            .and_then(|y| Spec::from_yaml(&y).ok())
            .map(|s| s.intent)
            .unwrap_or_else(|| id.replace('-', " "));
        out.push(AppInfo {
            id,
            intent,
            latest_run: latest.run_id.clone(),
            status: latest.status.clone(),
            versions: rs.len(),
            base: latest.base_name.clone(),
            forge: latest.forge_name.clone(),
            created: latest.created.clone(),
        });
    }
    out.sort_by(|a, b| b.created.cmp(&a.created));
    Ok(out)
}

/// Delete an app: every run version, its branch, and its committed provenance.
pub fn delete_app(repo: &Path, id: &str) -> Result<usize> {
    let mut n = 0;
    for r in runstate::list_runs(repo)? {
        if r.spec_ref.split('#').next() != Some(id) {
            continue;
        }
        let _ = Command::new("git")
            .args(["branch", "-D", &r.branch])
            .current_dir(repo)
            .output();
        let _ = std::fs::remove_dir_all(runstate::run_dir(repo, &r.run_id));
        if !r.attestation_repo_path.is_empty() {
            let _ = std::fs::remove_file(repo.join(&r.attestation_repo_path));
        }
        if !r.sbom_repo_path.is_empty() {
            let _ = std::fs::remove_file(repo.join(&r.sbom_repo_path));
        }
        n += 1;
    }
    Ok(n)
}

/// Export a run's committed source into a stable per-app directory (for "open folder").
pub fn export_app_dir(repo: &Path, run: &str) -> Result<std::path::PathBuf> {
    let rec = runstate::load_run(repo, run)?;
    let app_id = rec.spec_ref.split('#').next().unwrap_or(run);
    let dest = repo.join(".openfab").join("apps").join(app_id);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest)?;
    let ok = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "git -C '{}' archive '{}' | tar -x -C '{}'",
            repo.display(),
            rec.branch,
            dest.display()
        ))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("could not export the app's source");
    }
    Ok(dest)
}

/// Export EVERYTHING this run produced into one folder (for "open in Finder"): the source
/// and committed provenance (attestation and SBOM) from the run's branch, plus the
/// run-state (spec, acceptance log, timeline, events, generation prompt) under `_openfab_run/`.
pub fn export_run_bundle(repo: &Path, run: &str) -> Result<std::path::PathBuf> {
    let rec = runstate::load_run(repo, run)?;
    let dest = repo.join(".openfab").join("exports").join(run);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest)?;
    // 1. source + provenance, exactly as committed on the run's branch.
    let ok = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "git -C '{}' archive '{}' | tar -x -C '{}'",
            repo.display(),
            rec.branch,
            dest.display()
        ))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        bail!("could not export the run's source");
    }
    // 2. run-state (spec.yaml, run.json, timeline.md, events.jsonl, status.json, prompt.txt).
    let rs_dest = dest.join("_openfab_run");
    let _ = std::fs::create_dir_all(&rs_dest);
    if let Ok(entries) = std::fs::read_dir(runstate::run_dir(repo, run)) {
        for e in entries.flatten() {
            if e.path().is_file() {
                let _ = std::fs::copy(e.path(), rs_dest.join(e.file_name()));
            }
        }
    }
    // Be explicit about what travels with the artifact vs. what is local-only.
    let _ = std::fs::write(
        dest.join("README_ARTIFACTS.txt"),
        "OpenFab run artifacts\n\
         =====================\n\n\
         COMMITTED TO GIT (travels with the artifact, verifiable on any forge):\n\
         \x20 app/            the generated source\n\
         \x20 provenance/     the signed attestation (AI-BOM) + SBOM\n\n\
         LOCAL RUN-STATE (OpenFab's own notes — NOT committed to the artifact repo):\n\
         \x20 _openfab_run/   spec.yaml, prompt.txt, timeline.md, events.jsonl, run.json\n\n\
         Verify the committed half from anywhere with:  openfab verify-file --att provenance/<spec>.att.json\n",
    );
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runstate::RunRecord;

    fn tmp_repo(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "openfab-promote-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn save_fake(repo: &Path, run_id: &str, status: &str, acceptance_passed: bool) {
        let rec = RunRecord {
            run_id: run_id.to_string(),
            spec_ref: "demo#v1".to_string(),
            base_name: "claude-cli".to_string(),
            forge_kind: "local".to_string(),
            forge_name: "github-local".to_string(),
            base_runtime: "native".to_string(),
            status: status.to_string(),
            gate_mode: "solo".to_string(),
            branch: format!("openfab/draft/{run_id}"),
            pr_url: String::new(),
            attestation_repo_path: String::new(),
            sbom_repo_path: String::new(),
            acceptance: vec![],
            acceptance_passed,
            accepted: false,
            merged: false,
            parent_run: None,
            created: "t".to_string(),
        };
        runstate::save_run(repo, &rec, "id: demo\nversion: 1\nintent: t\n", "tl").unwrap();
    }

    fn git(repo: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn attest_signs_existing_files_and_verifies_offline() {
        let repo = tmp_repo("attest");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@t"]);
        git(&repo, &["config", "user.name", "t"]);
        // Realistic repo shape: the root commit is just a README; the factory's output lands
        // in a LATER commit (regression for the branch-from-root wipe — files in the root
        // commit would mask it). attest must still find + attest them.
        std::fs::write(repo.join("README.md"), "# project\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "root: readme"]);
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::write(repo.join("app/index.html"), "<div id=\"app\">hi</div>\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &["commit", "-qm", "factory output (non-root commit)"],
        );

        let spec = Spec::from_yaml(
            "id: attest-demo\nversion: 1\nintent: existing app\ntarget_dir: app\nacceptance:\n  - id: a1\n    check: \"test -f app/index.html\"\n    must_pass: true\n",
        )
        .unwrap();

        let rec = attest(&repo, spec, "solo", &Policy::default()).unwrap();
        // Files were attested (not generated), the contract ran, and the gate awaits sign-off.
        assert_eq!(rec.base_name, "attest");
        assert!(
            rec.acceptance_passed,
            "acceptance should pass on existing file"
        );
        assert!(!rec.accepted, "solo gate must still require a sign-off");
        let att = repo.join(&rec.attestation_repo_path);
        assert!(att.exists(), "attestation file should be written");

        // Default (attest-only) verification: signatures + digests, NO execution of the
        // producer-supplied contract — a signed check is not thereby safe to run.
        let r = reproduce_from_file(&repo, &att, &Policy::default(), false, None).unwrap();
        assert!(r.signature_valid && r.source_identical);
        assert!(!r.signers_checked, "no allowlist was given");
        assert!(!r.verified_fab_dids.is_empty(), "the fab DID must be reported");
        assert!(
            !r.checks_executed && r.checks.is_empty(),
            "attest-only must not execute"
        );
        assert!(r.producer_acceptance_passed, "self-report surfaced");
        assert!(
            !r.reproducible,
            "reproducible is only claimable after execution (R14)"
        );

        // Opt-in execution: the frozen contract actually runs and the claim upgrades.
        let r = reproduce_from_file(&repo, &att, &Policy::default(), true, None).unwrap();
        assert!(
            r.checks_executed && r.signature_valid && r.source_identical && r.all_acceptance_passed
        );
        assert!(r.reproducible);
    }

    #[test]
    fn verify_file_rejects_untrusted_signer_when_allowlist_given() {
        // Issue #56: `verify-file` must not call an artifact verified just because its
        // signature is self-consistent with the did:key carried INSIDE the attestation
        // — anyone can mint a fresh key. Supplying an allowlist that does not contain
        // the fab's DID must fail the check even though the signature is otherwise valid.
        let repo = tmp_repo("untrusted-signer");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@t"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::write(repo.join("app/index.html"), "<div id=\"app\">hi</div>\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "factory output"]);

        let spec = Spec::from_yaml(
            "id: untrusted-demo\nversion: 1\nintent: existing app\ntarget_dir: app\nacceptance:\n  - id: a1\n    check: \"test -f app/index.html\"\n    must_pass: true\n",
        )
        .unwrap();
        let rec = attest(&repo, spec, "solo", &Policy::default()).unwrap();
        let att = repo.join(&rec.attestation_repo_path);

        // No allowlist: self-consistency only, never reported as checked or trusted-by-default.
        let unchecked = reproduce_from_file(&repo, &att, &Policy::default(), false, None).unwrap();
        assert!(unchecked.signature_valid);
        assert!(!unchecked.signers_checked);

        // An allowlist that does not include this fab's DID must fail.
        let bogus_allowlist = SignerAllowlist {
            fab: vec!["did:key:zSomeoneElsesKey".to_string()],
            maintainers: vec![],
        };
        let rejected = reproduce_from_file(
            &repo,
            &att,
            &Policy::default(),
            false,
            Some(&bogus_allowlist),
        )
        .unwrap();
        assert!(rejected.signers_checked);
        assert!(rejected.signature_valid, "signature is still self-consistent");
        assert!(!rejected.fab_trusted, "fab DID is not on the allowlist");
        assert!(!rejected.reproducible);

        // The real fab DID, once allowlisted, is trusted.
        let real_allowlist = SignerAllowlist {
            fab: unchecked.verified_fab_dids.clone(),
            maintainers: vec![],
        };
        let accepted = reproduce_from_file(
            &repo,
            &att,
            &Policy::default(),
            false,
            Some(&real_allowlist),
        )
        .unwrap();
        assert!(accepted.signers_checked);
        assert!(accepted.fab_trusted);

        // Same rejection holds with --run-checks (execute_checks = true): an untrusted
        // signer must not become reproducible just because its (producer-authored)
        // checks happen to pass (GPT review of #56's fix: the prior test only covered
        // execute_checks = false, which would pass even without the fab_trusted gate).
        let rejected_with_checks = reproduce_from_file(
            &repo,
            &att,
            &Policy::default(),
            true,
            Some(&bogus_allowlist),
        )
        .unwrap();
        assert!(!rejected_with_checks.fab_trusted);
        assert!(
            !rejected_with_checks.reproducible,
            "an untrusted signer's checks passing must not make it reproducible"
        );
    }

    #[test]
    fn reproducible_requires_at_least_one_executed_check() {
        // R14 (no vacuous pass), found in GPT review of #56's fix: a pre-v0.2
        // attestation with zero embedded acceptance checks must never be called
        // "reproducible" just because an empty check list vacuously "all passed".
        let repo = tmp_repo("empty-checks");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@t"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::create_dir_all(repo.join("app")).unwrap();
        let content = "<div id=\"app\">hi</div>\n";
        std::fs::write(repo.join("app/index.html"), content).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "factory output"]);

        let fab = crate::core::identity::Identity::generate("fab").unwrap();
        let input = crate::core::provenance::GenerationInput {
            spec_ref: "empty-checks#v1".to_string(),
            app_name: "empty-checks".to_string(),
            source_bundle_sha256: "n/a".to_string(),
            agent_did: fab.did(),
            base_name: "mock".to_string(),
            model: "mock-1".to_string(),
            prompt: "build a thing".to_string(),
            params: serde_json::json!({}),
            generated: vec![crate::core::provenance::GeneratedRange {
                path: "app/index.html".to_string(),
                lines: "1".to_string(),
                sha256: sha256_hex(content.as_bytes()),
                author: "ai".to_string(),
            }],
            materials: vec![],
            acceptance_passed: true,
            acceptance: vec![], // pre-v0.2 shape: no embedded checks travel with the file
        };
        let att = Attestation::build_and_sign(input, &fab).unwrap();
        let allowlist = SignerAllowlist {
            fab: vec![fab.did()],
            maintainers: vec![],
        };

        let out = reproduce_with_mode(&repo, &att, &Policy::default(), true, Some(&allowlist))
            .unwrap();
        assert!(out.fab_trusted, "signer is on the allowlist");
        assert!(out.source_identical);
        assert!(out.checks.is_empty(), "no checks were embedded to run");
        assert!(
            !out.reproducible,
            "zero executed checks must not count as a reproduced contract"
        );
    }

    #[test]
    fn promote_refuses_non_draft_run() {
        let repo = tmp_repo("nondraft");
        save_fake(&repo, "r1", "blocked", true);
        // A blocked/release run is not a draft → must not be promotable.
        assert!(promote(&repo, "r1", "demo-v1-9".to_string(), &Policy::default()).is_err());
    }

    #[test]
    fn promote_refuses_failed_draft() {
        let repo = tmp_repo("faileddraft");
        save_fake(&repo, "r2", spec_cycle::DRAFT_STATUS, false);
        // A draft whose acceptance failed must not be promotable (no vacuous promotion, R14).
        assert!(promote(&repo, "r2", "demo-v1-9".to_string(), &Policy::default()).is_err());
    }
}
