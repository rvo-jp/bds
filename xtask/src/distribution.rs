//! Commit-bound packaging, transfer and explicitly requested remote operations.
use crate::command::{self, cmd};
use anyhow::{Context, Result, ensure};
use bdsctl::{
    bundle::{self, BuildInfo, InstallAction},
    util,
};
use flate2::{Compression, write::GzEncoder};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

const REPOSITORY: &str = "rvo-jp/bds";
fn git_at(root: &Path, args: &[&str]) -> Result<String> {
    let mut command = cmd!("git");
    command.current_dir(root).args(args);
    command::run(command)
}
fn git(args: &[&str]) -> Result<String> {
    git_at(&command::root(), args)
}
pub fn package(output: &Path, binary: &Path) -> Result<PathBuf> {
    package_at(&command::root(), output, binary)
}
fn package_at(repository: &Path, output: &Path, binary: &Path) -> Result<PathBuf> {
    let commit = git_at(repository, &["rev-parse", "HEAD"])?;
    bundle::commit(&commit)?;
    ensure!(
        git_at(
            repository,
            &["status", "--porcelain", "--untracked-files=normal"]
        )?
        .is_empty(),
        "コミット済みのクリーンなソースから配布してください"
    );
    let version = command::run(cmd!(binary, "--version"))?;
    ensure!(
        version.starts_with("bdsctl ") && version.ends_with(&format!(" ({commit})")),
        "本体とHEADのコミットが一致しません"
    );
    ensure!(
        !output.exists() || fs::read_dir(output)?.next().is_none(),
        "出力先を空にしてください"
    );
    fs::create_dir_all(output)?;
    let work = command::temporary("bds-package-")?;
    let root = work.0.join(bundle::NAME);
    fs::create_dir(&root)?;
    fs::copy(binary, root.join("bdsctl"))?;
    fs::set_permissions(root.join("bdsctl"), fs::Permissions::from_mode(0o755))?;
    fs::copy(repository.join("LICENSE"), root.join("LICENSE"))?;
    for name in bundle::ASSETS {
        fs::copy(repository.join("bdsctl/assets").join(name), root.join(name))?;
    }
    if let Some(report) = std::env::var_os("BDS_VALIDATION_REPORT") {
        fs::copy(report, root.join("validation.json"))?;
    }
    let workflow_run = match (
        std::env::var("GITHUB_REPOSITORY"),
        std::env::var("GITHUB_RUN_ID"),
    ) {
        (Ok(repo), Ok(id)) => Some(format!("https://github.com/{repo}/actions/runs/{id}")),
        _ => None,
    };
    util::json(
        &root.join("BUILD.json"),
        &BuildInfo {
            schema: 1,
            installer_schema: bundle::INSTALLER_SCHEMA,
            commit: commit.clone(),
            version,
            target: bundle::TARGET.into(),
            binary_sha256: util::hash(&root.join("bdsctl"))?,
            workflow_run,
        },
        0o644,
    )?;
    let mut names: Vec<_> = fs::read_dir(&root)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    names.sort();
    let mut manifest = String::new();
    for path in names {
        manifest.push_str(&format!(
            "{}  {}\n",
            util::hash(&path)?,
            path.file_name()
                .unwrap()
                .to_str()
                .context("ファイル名が不正です")?
        ));
    }
    fs::write(root.join("SHA256SUMS"), manifest)?;
    bundle::Bundle::verify(&root, &commit)?;
    let archive = output.join(format!("{}.tar.gz", bundle::NAME));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&archive)?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    tar.follow_symlinks(false);
    tar.append_dir_all(bundle::NAME, &root)?;
    tar.into_inner()?.finish()?.sync_all()?;
    fs::write(
        output.join(format!(
            "{}.sha256",
            archive.file_name().unwrap().to_string_lossy()
        )),
        format!(
            "{}  {}\n",
            util::hash(&archive)?,
            archive.file_name().unwrap().to_string_lossy()
        ),
    )?;
    println!("配布物: {} ({commit})", archive.display());
    Ok(archive)
}
fn host(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-@:[]".contains(&c)),
        "SSHホストが不正です"
    );
    Ok(())
}
fn ssh_command(host_name: &str) -> Result<Command> {
    host(host_name)?;
    let mut c = cmd!("ssh", "-o", "BatchMode=yes", "-o", "IPQoS=none");
    if let Some(key) = std::env::var_os("BDS_SSH_KEY") {
        c.args(["-i"]);
        c.arg(key);
        c.args(["-o", "IdentitiesOnly=yes"]);
    }
    c.arg(host_name);
    Ok(c)
}
fn remote(host: &str, text: &str) -> Result<String> {
    let mut c = ssh_command(host)?;
    c.arg(text);
    command::run(c)
}
fn bundle_path(value: &str) -> Result<()> {
    let prefix = "/var/tmp/bdsctl-deploy-";
    let suffix = "/bdsctl-linux-x86_64";
    let id = value
        .strip_prefix(prefix)
        .and_then(|v| v.strip_suffix(suffix))
        .context("転送先が不正です")?;
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "転送先が不正です"
    );
    Ok(())
}
#[derive(Debug)]
pub struct Staged {
    pub host: String,
    pub directory: String,
    pub commit: String,
}
fn unpack(archive: &Path, destination: &Path, commit: &str) -> Result<bundle::Bundle> {
    let decoder = flate2::read::GzDecoder::new(fs::File::open(archive)?);
    let mut archive = tar::Archive::new(decoder);
    let mut names = std::collections::BTreeSet::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let parts: Vec<_> = path.components().collect();
        ensure!(
            parts.first() == Some(&std::path::Component::Normal(bundle::NAME.as_ref()))
                && parts.len() <= 2
                && parts
                    .iter()
                    .all(|p| matches!(p, std::path::Component::Normal(_)))
                && names.insert(path.clone()),
            "配布アーカイブのパスが不正です"
        );
        let kind = entry.header().entry_type();
        ensure!(
            (parts.len() == 1 && kind.is_dir()) || (parts.len() == 2 && kind.is_file()),
            "配布アーカイブに通常ファイル以外があります"
        );
        ensure!(
            entry.size() <= 256 * 1024 * 1024 && names.len() <= 32,
            "配布物が大きすぎます"
        );
        ensure!(entry.unpack_in(destination)?, "配布物を展開できません");
    }
    bundle::Bundle::verify(&destination.join(bundle::NAME), commit)
}
pub fn stage(host: &str, revision: &str, tag: Option<&str>) -> Result<Staged> {
    self::host(host)?;
    ensure!(
        !revision.starts_with('-') && !revision.contains(['\n', '\r']),
        "コミットの指定が不正です"
    );
    let commit = git(&["rev-parse", &format!("{revision}^{{commit}}")])?;
    bundle::commit(&commit)?;
    let work = command::temporary("bds-stage-")?;
    if let Some(tag) = tag {
        ensure!(
            tag.starts_with('v') && !tag.chars().any(char::is_whitespace),
            "タグが不正です"
        );
        command::run(cmd!(
            "gh",
            "release",
            "download",
            tag,
            "--repo",
            REPOSITORY,
            "--pattern",
            "bdsctl-linux-x86_64.tar.gz*",
            "--dir",
            &work.0
        ))?;
    } else {
        let run = command::run(cmd!(
            "gh",
            "run",
            "list",
            "--repo",
            REPOSITORY,
            "--workflow",
            "ci.yml",
            "--commit",
            &commit,
            "--status",
            "success",
            "--json",
            "databaseId",
            "--jq",
            ".[0].databaseId // empty"
        ))?;
        ensure!(
            !run.is_empty(),
            "指定コミットのCI成功を先に確認してください"
        );
        command::run(cmd!(
            "gh",
            "run",
            "download",
            run,
            "--repo",
            REPOSITORY,
            "--name",
            format!("bdsctl-linux-x86_64-{commit}"),
            "--dir",
            &work.0
        ))?;
    }
    let archive = work.0.join("bdsctl-linux-x86_64.tar.gz");
    let checksum = fs::read_to_string(work.0.join("bdsctl-linux-x86_64.tar.gz.sha256"))?;
    ensure!(
        checksum.trim() == format!("{}  bdsctl-linux-x86_64.tar.gz", util::hash(&archive)?),
        "配布物のチェックサムが一致しません"
    );
    let checked = work.0.join("checked");
    fs::create_dir(&checked)?;
    let verified = unpack(&archive, &checked, &commit)?;
    let parent = remote(host, "mktemp -d /var/tmp/bdsctl-deploy-XXXXXXXX")?;
    let directory = format!("{parent}/{}", bundle::NAME);
    bundle_path(&directory)?;
    let mut c = cmd!(
        "scp",
        "-O",
        "-l",
        std::env::var("BDS_SCP_KBIT").unwrap_or_else(|_| "1024".into()),
        "-o",
        "BatchMode=yes",
        "-o",
        "IPQoS=none"
    );
    if let Some(key) = std::env::var_os("BDS_SSH_KEY") {
        c.arg("-i").arg(key).args(["-o", "IdentitiesOnly=yes"]);
    }
    c.arg(&archive).arg(format!("{host}:{parent}/"));
    command::run(c)?;
    remote(
        host,
        &format!(
            "cd '{parent}' && printf '%s  %s\\n' '{}' 'bdsctl-linux-x86_64.tar.gz' | sha256sum -c - && tar -xzf bdsctl-linux-x86_64.tar.gz",
            util::hash(&archive)?
        ),
    )?;
    remote(
        host,
        &format!("cd '{directory}' && sha256sum -c SHA256SUMS"),
    )?;
    ensure!(
        remote(host, &format!("'{directory}/bdsctl' --version"))? == verified.info.version,
        "転送した本体の版が一致しません"
    );
    println!("転送・検証済み: {directory}\nコミット: {commit}\nサービスと設定は変更していません。");
    Ok(Staged {
        host: host.into(),
        directory,
        commit,
    })
}
pub fn apply(host: &str, directory: &str, commit: &str, operation: InstallAction) -> Result<()> {
    bundle_path(directory)?;
    bundle::commit(commit)?;
    let installer = format!("{directory}/bdsctl");
    // Machine-readable contract from the candidate itself; never infer support from help text.
    let checked = remote(
        host,
        &format!("'{installer}' bundle-check '{directory}' '{commit}'"),
    )?;
    let info: BuildInfo = serde_json::from_str(&checked).context("配布形式を確認できません")?;
    ensure!(
        info.schema == 1
            && info.installer_schema == bundle::INSTALLER_SCHEMA
            && info.commit == commit
            && info.target == bundle::TARGET,
        "対応していない配布形式です"
    );
    let mut command = ssh_command(host)?;
    command.arg(format!(
        "'{installer}' {operation} '{directory}' '{commit}'"
    ));
    let output = command::run_with(command, std::time::Duration::from_secs(3600))?;
    println!("{output}");
    Ok(())
}

pub fn deploy(host: &str, revision: &str) -> Result<()> {
    let staged = stage(host, revision, None)?;
    apply(
        &staged.host,
        &staged.directory,
        &staged.commit,
        InstallAction::Upgrade,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_inputs_cannot_inject_shell_or_ssh_options() {
        for h in ["-oProxyCommand=bad", "host\ncommand", "user@host command"] {
            assert!(host(h).is_err());
        }
        for p in [
            "/tmp/bundle",
            "/var/tmp/bdsctl-deploy-x';id;/bdsctl-linux-x86_64",
            "/var/tmp/bdsctl-deploy-x/../bdsctl-linux-x86_64",
        ] {
            assert!(bundle_path(p).is_err());
        }
        bundle_path("/var/tmp/bdsctl-deploy-abc123/bdsctl-linux-x86_64").unwrap();
    }
    fn repository() -> (util::CleanupDir, std::path::PathBuf, String) {
        let work = command::temporary("bds-package-test-").unwrap();
        let repo = work.0.join("repo");
        fs::create_dir_all(repo.join("bdsctl/assets")).unwrap();
        fs::write(repo.join("LICENSE"), "fixture").unwrap();
        for name in bundle::ASSETS {
            fs::write(repo.join("bdsctl/assets").join(name), "fixture").unwrap();
        }
        git_at(&repo, &["init", "-q"]).unwrap();
        git_at(&repo, &["add", "."]).unwrap();
        git_at(
            &repo,
            &[
                "-c",
                "user.name=BDS test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        )
        .unwrap();
        let revision = git_at(&repo, &["rev-parse", "HEAD"]).unwrap();
        let binary = work.0.join("program");
        fs::write(
            &binary,
            format!("#!/bin/sh\nprintf '%s\\n' 'bdsctl 0.1.0 ({revision})'\n"),
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        (work, binary, revision)
    }
    #[test]
    fn package_round_trip_has_only_server_files_and_verifies_without_source() {
        let (work, binary, revision) = repository();
        let out = work.0.join("out");
        let archive = package_at(&work.0.join("repo"), &out, &binary).unwrap();
        let unpack = work.0.join("unpack");
        fs::create_dir(&unpack).unwrap();
        let bundle = super::unpack(&archive, &unpack, &revision).unwrap();
        assert!(!bundle.root.join("src").exists());
        assert!(!bundle.root.join("xtask").exists());
        assert!(package_at(&work.0.join("repo"), &out, &binary).is_err());
    }
    #[test]
    fn transfer_rejects_archive_links_before_they_can_escape_the_staging_directory() {
        let work = command::temporary("bds-archive-test-").unwrap();
        let archive = work.0.join("linked.tar.gz");
        let mut tar = tar::Builder::new(GzEncoder::new(
            fs::File::create(&archive).unwrap(),
            Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        tar.append_link(
            &mut header,
            format!("{}/bdsctl", bundle::NAME),
            "/etc/passwd",
        )
        .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let destination = work.0.join("unpack");
        fs::create_dir(&destination).unwrap();
        assert!(unpack(&archive, &destination, &"a".repeat(40)).is_err());
        assert!(fs::read_dir(destination).unwrap().next().is_none());
    }
    #[test]
    fn package_rejects_dirty_source_and_a_binary_from_a_different_commit() {
        let (work, binary, _) = repository();
        let repo = work.0.join("repo");
        let out = work.0.join("out");
        fs::write(repo.join("dirty"), "uncommitted").unwrap();
        assert!(package_at(&repo, &out, &binary).is_err());
        assert!(!out.exists());
        fs::remove_file(repo.join("dirty")).unwrap();
        fs::write(
            &binary,
            "#!/bin/sh\nprintf 'bdsctl 0.1.0 (development)\\n'\n",
        )
        .unwrap();
        assert!(package_at(&repo, &out, &binary).is_err());
        assert!(!out.exists());
    }
}
