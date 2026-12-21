//! The source-free distribution format shared by the server and xtask.
use crate::util;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const ASSETS: &[&str] = &[
    "bds.toml.example",
    "Caddyfile.example",
    "ufw-bds.after-init.sh",
    "ufw-ipban.nft.example",
    "ufw-ip-history.nft.example",
    "rsyslog-bds-ip-history.conf",
];
pub const INSTALLER_SCHEMA: u32 = 1;
crate::model::text_enum! {
    pub enum InstallAction {
        Install => "install-bundle",
        Upgrade => "upgrade-bundle",
        Resume => "resume-bundle",
    }
}
pub const TARGET: &str = "x86_64-unknown-linux-musl";
pub const NAME: &str = "bdsctl-linux-x86_64";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildInfo {
    pub schema: u32,
    #[serde(default)]
    pub installer_schema: u32,
    pub commit: String,
    pub version: String,
    pub target: String,
    pub binary_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_run: Option<String>,
}

pub fn commit(value: &str) -> Result<()> {
    ensure!(
        value.len() == 40
            && value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "40桁の小文字コミットIDが必要です"
    );
    Ok(())
}

#[derive(Debug)]
pub struct Bundle {
    pub root: PathBuf,
    pub info: BuildInfo,
}
impl Bundle {
    /// Validate membership as well as hashes: no links, unlisted extras or missing files.
    pub fn verify(root: &Path, expected: &str) -> Result<Self> {
        commit(expected)?;
        let root = fs::canonicalize(root)?;
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            ensure!(
                entry.file_type()?.is_file(),
                "配布物にリンク・ディレクトリがあります"
            );
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("ファイル名が不正です"))?;
            if name != "SHA256SUMS" {
                files.insert(name, util::hash(&entry.path())?);
            }
        }
        let manifest = fs::read_to_string(root.join("SHA256SUMS"))?;
        let mut expected_files = BTreeMap::new();
        for line in manifest.lines() {
            let (digest, name) = line
                .split_once("  ")
                .context("チェックサム一覧が不正です")?;
            ensure!(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                "チェックサムが不正です"
            );
            ensure!(
                !name.is_empty()
                    && !name.contains(['/', '\\'])
                    && !matches!(name, "." | ".." | "SHA256SUMS"),
                "配布物のパスが不正です"
            );
            ensure!(
                expected_files
                    .insert(name.to_string(), digest.to_string())
                    .is_none(),
                "チェックサム一覧が重複しています"
            );
        }
        ensure!(
            files == expected_files,
            "配布物の構成またはチェックサムが一致しません"
        );
        for name in [
            "bdsctl",
            "BUILD.json",
            "LICENSE",
            "bds.toml.example",
            "Caddyfile.example",
        ] {
            ensure!(
                files.contains_key(name),
                "必要な配布ファイルがありません: {name}"
            );
        }
        let info: BuildInfo = util::read_json(&root.join("BUILD.json"))?;
        ensure!(
            info.schema == 1
                && info.installer_schema == INSTALLER_SCHEMA
                && info.commit == expected
                && info.target == TARGET,
            "配布情報と指定コミットが一致しません"
        );
        ensure!(
            info.version.starts_with("bdsctl ")
                && info.version.ends_with(&format!(" ({expected})")),
            "配布バージョンが一致しません"
        );
        ensure!(
            files.get("bdsctl") == Some(&info.binary_sha256),
            "本体とビルド情報が一致しません"
        );
        Ok(Self { root, info })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    fn fixture() -> (util::CleanupDir, String) {
        let root = std::env::temp_dir().join(format!("bds-bundle-{}", util::nonce().unwrap()));
        fs::create_dir(&root).unwrap();
        let commit = "a".repeat(40);
        fs::write(root.join("bdsctl"), b"fixture binary").unwrap();
        for name in ASSETS.iter().copied().chain(["LICENSE"]) {
            fs::write(root.join(name), b"fixture").unwrap();
        }
        util::json(
            &root.join("BUILD.json"),
            &BuildInfo {
                schema: 1,
                installer_schema: INSTALLER_SCHEMA,
                commit: commit.clone(),
                version: format!("bdsctl 0.1.0 ({commit})"),
                target: TARGET.into(),
                binary_sha256: util::hash(&root.join("bdsctl")).unwrap(),
                workflow_run: None,
            },
            0o644,
        )
        .unwrap();
        manifest(&root);
        (util::CleanupDir(root), commit)
    }
    fn manifest(root: &Path) {
        let mut names: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != "SHA256SUMS")
            .collect();
        names.sort();
        let text: String = names
            .iter()
            .map(|p| {
                format!(
                    "{}  {}\n",
                    util::hash(p).unwrap(),
                    p.file_name().unwrap().to_str().unwrap()
                )
            })
            .collect();
        fs::write(root.join("SHA256SUMS"), text).unwrap();
    }
    #[test]
    fn validates_source_free_bundle_and_rejects_damage_wrong_commit_and_missing_manifest() {
        let (root, commit) = fixture();
        Bundle::verify(&root.0, &commit).unwrap();
        assert!(Bundle::verify(&root.0, &"b".repeat(40)).is_err());
        fs::write(root.0.join("bdsctl"), "changed").unwrap();
        assert!(Bundle::verify(&root.0, &commit).is_err());
        fs::remove_file(root.0.join("SHA256SUMS")).unwrap();
        assert!(Bundle::verify(&root.0, &commit).is_err());
    }
    #[test]
    fn rejects_unlisted_files_and_links_even_to_valid_contents() {
        let (root, commit) = fixture();
        fs::write(root.0.join("extra"), "unexpected").unwrap();
        assert!(Bundle::verify(&root.0, &commit).is_err());
        fs::remove_file(root.0.join("extra")).unwrap();
        fs::rename(root.0.join("LICENSE"), root.0.join("original")).unwrap();
        symlink("original", root.0.join("LICENSE")).unwrap();
        assert!(Bundle::verify(&root.0, &commit).is_err());
    }
}
