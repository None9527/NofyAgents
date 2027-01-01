use std::io::Write;
use std::path::Path;

use chrono::Utc;
use flate2::{Compression, write::ZlibEncoder};
use nofy_memory::model::{
    CaptureRollout, ContentHash, MemoryScope, Observation, ObservationId, ObservationKind,
    ObservationStatus, ObservationView, ProjectId, ProjectValidity, Provenance, Topic, TopicId,
    TopicOrigin, TopicPath,
};
use uuid::Uuid;

fn write_loose_commit(objects_dir: &Path, oid: &str, parents: &[&str], message: &str) {
    let mut body = String::from("tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n");
    for parent in parents {
        body.push_str(&format!("parent {parent}\n"));
    }
    body.push_str("author Nofy Test <test@nofy.invalid> 1700000000 +0000\n");
    body.push_str("committer Nofy Test <test@nofy.invalid> 1700000000 +0000\n\n");
    body.push_str(message);
    body.push('\n');
    let raw = format!("commit {}\0{body}", body.len());
    let obj_path = objects_dir.join(&oid[..2]).join(&oid[2..]);
    std::fs::create_dir_all(obj_path.parent().unwrap()).unwrap();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw.as_bytes()).unwrap();
    std::fs::write(obj_path, encoder.finish().unwrap()).unwrap();
}

fn init_git_fixture(repo_dir: &Path, origin_url: Option<&str>, root_oid: &str, tip_oid: &str) {
    let git_dir = repo_dir.join(".git");
    std::fs::create_dir_all(git_dir.join("objects")).unwrap();
    std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    write_loose_commit(&git_dir.join("objects"), root_oid, &[], "initial");
    if tip_oid != root_oid {
        write_loose_commit(&git_dir.join("objects"), tip_oid, &[root_oid], "tip");
    }
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(git_dir.join("refs/heads/main"), format!("{tip_oid}\n")).unwrap();
    if let Some(url) = origin_url {
        std::fs::write(
            git_dir.join("config"),
            format!("[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = {url}\n"),
        )
        .unwrap();
    } else {
        std::fs::write(
            git_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();
    }
}

fn attach_worktree(repo_dir: &Path, worktree_name: &str, worktree_dir: &Path, head_content: &str) {
    let wt_meta = repo_dir.join(".git/worktrees").join(worktree_name);
    std::fs::create_dir_all(&wt_meta).unwrap();
    std::fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
    std::fs::write(wt_meta.join("HEAD"), head_content).unwrap();

    std::fs::create_dir_all(worktree_dir).unwrap();
    let repo_name = repo_dir.file_name().unwrap().to_string_lossy();
    std::fs::write(
        worktree_dir.join(".git"),
        format!("gitdir: ../{repo_name}/.git/worktrees/{worktree_name}\n"),
    )
    .unwrap();
}

fn provenance() -> Provenance {
    Provenance {
        session_id: "session-1".to_string(),
        turn_id: "turn-1".to_string(),
        model: "test-model".to_string(),
        prompt_version: "memory-capture-v1".to_string(),
        source_hash: ContentHash::parse(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap(),
    }
}

fn project_scope() -> MemoryScope {
    MemoryScope::Project(
        ProjectId::from_repository_fingerprint("https://example.com/acme/project.git@root-commit")
            .unwrap(),
    )
}

#[test]
fn project_id_is_stable_for_the_same_repository_fingerprint() {
    let first =
        ProjectId::from_repository_fingerprint("https://example.com/acme/repo@abc").unwrap();
    let second =
        ProjectId::from_repository_fingerprint("https://example.com/acme/repo@abc").unwrap();
    let other =
        ProjectId::from_repository_fingerprint("https://example.com/acme/repo@def").unwrap();

    assert_eq!(first, second);
    assert_ne!(first, other);
    assert!(!first.as_uuid().is_nil());
}

#[test]
fn repository_fingerprint_rejects_empty_input() {
    assert!(ProjectId::from_repository_fingerprint("  ").is_err());
}

#[test]
fn non_git_project_identity_is_stable_for_a_canonical_path() {
    let project = tempfile::tempdir().unwrap();
    let first = ProjectId::resolve(project.path()).unwrap();
    let second = ProjectId::resolve(project.path()).unwrap();
    assert_eq!(first, second);
}

#[test]
fn linked_worktree_shares_project_identity() {
    let fixture = tempfile::tempdir().unwrap();
    let repository_path = fixture.path().join("repository");
    let worktree_path = fixture.path().join("linked");
    let root_oid = "1111111111111111111111111111111111111111";

    // Without origin: both main checkout and worktree resolve via git-common:<commondir>
    init_git_fixture(&repository_path, None, root_oid, root_oid);
    std::fs::write(
        repository_path.join(".git/refs/heads/linked"),
        format!("{root_oid}\n"),
    )
    .unwrap();
    attach_worktree(
        &repository_path,
        "linked",
        &worktree_path,
        "ref: refs/heads/linked\n",
    );

    let main_no_origin = ProjectId::resolve(&repository_path).unwrap();
    let wt_no_origin = ProjectId::resolve(&worktree_path).unwrap();
    assert_eq!(main_no_origin, wt_no_origin);

    // With origin: both main checkout, nested subdir, and worktree resolve via git:<remote>@<root>
    let expected_with_origin = ProjectId::from_repository_fingerprint(&format!(
        "git:https://example.com/acme/demo@{root_oid}"
    ))
    .unwrap();
    std::fs::write(
        repository_path.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://example.com/acme/demo.git/\n",
    )
    .unwrap();
    let nested = repository_path.join("src/nested");
    std::fs::create_dir_all(&nested).unwrap();

    assert_eq!(
        ProjectId::resolve(&repository_path).unwrap(),
        expected_with_origin
    );
    assert_eq!(ProjectId::resolve(&nested).unwrap(), expected_with_origin);
    assert_eq!(
        ProjectId::resolve(&worktree_path).unwrap(),
        expected_with_origin
    );
    assert_ne!(main_no_origin, expected_with_origin);
}

#[test]
fn project_id_resolves_packed_refs_detached_head_clones_and_bare_repos() {
    let fixture = tempfile::tempdir().unwrap();
    let root_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let tip_oid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Two separate clones of the same origin + root commit must produce identical ProjectId
    let clone_a = fixture.path().join("clone-a");
    let clone_b = fixture.path().join("clone-b");
    init_git_fixture(
        &clone_a,
        Some("https://example.com/acme/project.git"),
        root_oid,
        tip_oid,
    );
    init_git_fixture(
        &clone_b,
        Some("https://example.com/acme/project.git/"),
        root_oid,
        tip_oid,
    );

    // Move clone-a's main branch into packed-refs only
    std::fs::remove_file(clone_a.join(".git/refs/heads/main")).unwrap();
    std::fs::write(
        clone_a.join(".git/packed-refs"),
        format!("# pack-refs with: peeled\n{tip_oid} refs/heads/main\n"),
    )
    .unwrap();

    // Put clone-b into detached HEAD
    std::fs::write(clone_b.join(".git/HEAD"), format!("{tip_oid}\n")).unwrap();

    let id_a = ProjectId::resolve(&clone_a).unwrap();
    let id_b = ProjectId::resolve(&clone_b).unwrap();
    let expected = ProjectId::from_repository_fingerprint(&format!(
        "git:https://example.com/acme/project@{root_oid}"
    ))
    .unwrap();
    assert_eq!(id_a, expected);
    assert_eq!(id_b, expected);

    // Bare repository with same origin and root commit
    let bare = fixture.path().join("project.git");
    std::fs::create_dir_all(bare.join("objects")).unwrap();
    std::fs::create_dir_all(bare.join("refs/heads")).unwrap();
    write_loose_commit(&bare.join("objects"), root_oid, &[], "root");
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(bare.join("refs/heads/main"), format!("{root_oid}\n")).unwrap();
    std::fs::write(
        bare.join("config"),
        "[remote \"origin\"]\n\turl = https://example.com/acme/project.git\n",
    )
    .unwrap();
    assert_eq!(ProjectId::resolve(&bare).unwrap(), expected);
}

#[test]
fn unborn_branch_falls_back_to_git_common_identity() {
    let fixture = tempfile::tempdir().unwrap();
    let repo_dir = fixture.path().join("unborn");
    let git_dir = repo_dir.join(".git");
    std::fs::create_dir_all(git_dir.join("objects")).unwrap();
    std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        git_dir.join("config"),
        "[remote \"origin\"]\n\turl = https://example.com/acme/unborn.git\n",
    )
    .unwrap();

    let expected = ProjectId::from_repository_fingerprint(&format!(
        "git-common:{}",
        dunce::canonicalize(&git_dir).unwrap().to_string_lossy()
    ))
    .unwrap();
    assert_eq!(ProjectId::resolve(&repo_dir).unwrap(), expected);
}

#[test]
fn workspace_repository_resolves_consistently_across_nested_directories() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_dir = crate_dir.join("src");
    let id_crate = ProjectId::resolve(crate_dir).unwrap();
    let id_src = ProjectId::resolve(&src_dir).unwrap();
    assert_eq!(id_crate, id_src);
    assert!(!id_crate.as_uuid().is_nil());
}

#[test]
fn ids_reject_nil_uuid() {
    assert!(ObservationId::try_from(Uuid::nil()).is_err());
    assert!(TopicId::try_from(Uuid::nil()).is_err());
    assert!(ProjectId::try_from(Uuid::nil()).is_err());
}

#[test]
fn topic_path_accepts_normalized_relative_markdown_path() {
    let path = TopicPath::parse("preferences/editor.md").unwrap();
    assert_eq!(path.as_str(), "preferences/editor.md");
}

#[test]
fn topic_path_rejects_escape_absolute_and_non_markdown_paths() {
    assert!(TopicPath::parse("../secret.md").is_err());
    assert!(TopicPath::parse("/tmp/secret.md").is_err());
    assert!(TopicPath::parse("preferences/./editor.md").is_err());
    assert!(TopicPath::parse("preferences/editor.txt").is_err());
}

#[test]
fn correction_requires_superseded_observation() {
    let observation = Observation {
        id: ObservationId::new(),
        scope: MemoryScope::Personal,
        kind: ObservationKind::UserCorrection,
        statement: "I now live in Shanghai".to_string(),
        keywords: vec!["location".to_string()],
        aliases: vec![],
        supersedes: vec![],
        project_validity: None,
        provenance: provenance(),
        content_hash: ContentHash::parse(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        )
        .unwrap(),
        created_at: Utc::now(),
    };

    assert!(observation.validate().is_err());
}

#[test]
fn superseded_observation_is_not_recallable() {
    let observation = Observation {
        id: ObservationId::new(),
        scope: MemoryScope::Personal,
        kind: ObservationKind::User,
        statement: "I live in Beijing".to_string(),
        keywords: vec!["location".to_string()],
        aliases: vec![],
        supersedes: vec![],
        project_validity: None,
        provenance: provenance(),
        content_hash: ContentHash::parse(
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        )
        .unwrap(),
        created_at: Utc::now(),
    };
    observation.validate().unwrap();

    assert!(
        !ObservationView {
            observation,
            status: ObservationStatus::Superseded,
            resolved_by: Some(ObservationId::new()),
        }
        .is_recallable()
    );
}

#[test]
fn personal_objects_must_not_have_project_validity() {
    let topic = Topic {
        id: TopicId::new(),
        scope: MemoryScope::Personal,
        path: TopicPath::parse("profile/location.md").unwrap(),
        title: "Location".to_string(),
        description: "Current city".to_string(),
        body: "Shanghai".to_string(),
        origin: TopicOrigin::User,
        pinned: true,
        project_validity: Some(ProjectValidity::ProjectWide),
        revision: 1,
        content_hash: ContentHash::parse(
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        )
        .unwrap(),
        evidence: vec![ObservationId::new()],
    };

    assert!(topic.validate().is_err());
}

#[test]
fn project_objects_require_explicit_validity() {
    let topic = Topic {
        id: TopicId::new(),
        scope: project_scope(),
        path: TopicPath::parse("architecture/database.md").unwrap(),
        title: "Database".to_string(),
        description: "Project database decision".to_string(),
        body: "Use SQLite for local state".to_string(),
        origin: TopicOrigin::Curator,
        pinned: false,
        project_validity: None,
        revision: 1,
        content_hash: ContentHash::parse(
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        )
        .unwrap(),
        evidence: vec![ObservationId::new()],
    };

    assert!(topic.validate().is_err());
}

#[test]
fn branch_local_validity_requires_ref_and_commit() {
    let invalid = ProjectValidity::BranchLocal {
        git_ref: "".to_string(),
        anchor_commit: "abc123".to_string(),
    };
    assert!(invalid.validate().is_err());

    let valid = ProjectValidity::BranchLocal {
        git_ref: "refs/heads/feature".to_string(),
        anchor_commit: "abc123".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn serde_contract_uses_stable_snake_case_tags() {
    assert_eq!(
        serde_json::to_value(CaptureRollout::RecordOnly).unwrap(),
        serde_json::json!("record_only")
    );
    assert_eq!(
        serde_json::to_value(ObservationKind::UserCorrection).unwrap(),
        serde_json::json!("user_correction")
    );
    assert_eq!(
        serde_json::to_value(ProjectValidity::ProjectWide).unwrap(),
        serde_json::json!({ "kind": "project_wide" })
    );
}

#[test]
fn serde_rejects_invalid_domain_newtypes() {
    assert!(
        serde_json::from_str::<ObservationId>(r#""00000000-0000-0000-0000-000000000000""#).is_err()
    );
    assert!(serde_json::from_str::<ContentHash>(r#""not-a-content-hash""#).is_err());
    assert!(serde_json::from_str::<TopicPath>(r#""../escape.md""#).is_err());
}
