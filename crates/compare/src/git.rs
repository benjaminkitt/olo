//! Local object reads only. No checkout, external diff driver, filters,
//! hooks, network fetches or changes to the index.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use git2::{ObjectType, Repository};
use olo_kit::tr;

use crate::{
    editor::Draft,
    files::{self, Version, check},
};

fn repository(path: &Path) -> Result<Repository, String> {
    let root = path.parent().ok_or_else(|| tr!("Choose a file in a Git working tree.").to_owned())?;
    let repo = Repository::discover(root).map_err(|e| e.message().to_owned())?;
    if repo.workdir().is_none() {
        return Err(tr!("Choose a file in a Git working tree.").into());
    }
    Ok(repo)
}

pub(crate) fn refs(path: &Path, stop: &AtomicBool) -> Result<Vec<String>, String> {
    let repo = repository(path)?;
    let mut names = vec!["HEAD".to_string(), "HEAD~1".to_string()];
    let branches = repo.branches(None).map_err(|e| e.message().to_owned())?;
    for entry in branches.take(1024) {
        check(stop)?;
        if let Ok((branch, _)) = entry
            && let Ok(Some(name)) = branch.name()
            && name.len() < 256
        {
            names.push(name.into());
        }
    }
    Ok(names)
}

fn read(repo: &Repository, path: &Path, rev: &str, stop: &AtomicBool) -> Result<(Arc<String>, Option<Version>), String> {
    check(stop)?;
    if rev.is_empty() {
        let (text, version) = files::load(path, stop)?;
        return Ok((text, Some(version)));
    }
    if rev.len() > 256 || rev.contains(['\0', ':']) || rev.starts_with('-') {
        return Err(tr!("Enter a branch, tag or commit.").into());
    }
    let err = |e: git2::Error| tr!("Couldn’t read Git revision “{}”. {}", rev, e.message());
    let name = path.strip_prefix(repo.workdir().unwrap()).map_err(|_| tr!("Choose a file in this working tree.").to_owned())?;
    let commit = repo.revparse_single(rev).and_then(|o| o.peel_to_commit()).map_err(err)?;
    let tree = commit.tree().map_err(err)?;
    let entry = tree.get_path(name).map_err(err)?;
    if entry.kind() != Some(ObjectType::Blob) || entry.filemode() == 0o120000 {
        return Err(tr!("Choose a regular file.").into());
    }
    let (size, _) = repo.odb().and_then(|odb| odb.read_header(entry.id())).map_err(err)?;
    if size > files::TEXT_BYTES as usize {
        return Err(tr!("Choose UTF-8 text up to 8 MiB.").into());
    }
    let blob = repo.find_blob(entry.id()).map_err(err)?;
    let text = std::str::from_utf8(blob.content()).map_err(|_| tr!("Choose a UTF-8 text file.").to_owned())?;
    files::checked_lines(text)?;
    Ok((Arc::new(text.to_owned()), None))
}

pub(crate) fn compare(paths: &[PathBuf; 2], refs: [String; 2], stop: &AtomicBool) -> Result<Draft, String> {
    // Save As can put the editable copy outside the repository. Only
    // the side that names a Git revision determines the object path.
    let historical = refs.iter().position(|r| !r.is_empty()).ok_or_else(|| tr!("Enter a branch, tag or commit.").to_owned())?;
    if paths[0] != paths[1] && !refs[1 - historical].is_empty() {
        return Err(tr!("Choose a file in this working tree.").into());
    }
    let repo = repository(&paths[historical])?;
    let (a, ver_a) = read(&repo, &paths[0], &refs[0], stop)?;
    let (b, ver_b) = read(&repo, &paths[1], &refs[1], stop)?;
    Ok(Draft { text: [a, b, Arc::default()], versions: [ver_a, ver_b, None], revisions: refs, ..Default::default() })
}

pub(crate) fn base(path: &Path, refs: &[String; 2], stop: &AtomicBool) -> Result<Arc<String>, String> {
    let repo = repository(path)?;
    let id = |rev: &str| repo.revparse_single(if rev.is_empty() { "HEAD" } else { rev }).and_then(|obj| obj.peel_to_commit()).map(|c| c.id()).map_err(|e| e.message().to_owned());
    let oid = repo.merge_base(id(&refs[0])?, id(&refs[1])?).map_err(|e| e.message().to_owned())?;
    Ok(read(&repo, path, &oid.to_string(), stop)?.0)
}
