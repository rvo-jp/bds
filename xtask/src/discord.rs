use anyhow::{Result, ensure};
use bdsctl::{config::Config, util};
use std::io::Read;

pub fn register(path: &std::path::Path) -> Result<()> {
    let c = Config::load(path)?;
    ensure!(c.discord.enabled, "Discord設定が必要です");
    let mut token = String::new();
    std::io::stdin().take(1024).read_to_string(&mut token)?;
    let token = token.trim();
    ensure!(
        !token.is_empty() && !token.contains(['\r', '\n']),
        "Bot Tokenを標準入力に渡してください"
    );
    let url = format!(
        "https://discord.com/api/v10/applications/{}/guilds/{}/commands",
        c.discord.application_id, c.discord.guild_id
    );
    let commands = bdsctl::discord::command_definitions();
    ensure!(
        util::https_agent(15)
            .put(&url)
            .header("Authorization", format!("Bot {token}"))
            .send_json(commands)
            .is_ok(),
        "コマンド登録に失敗しました。Token・アプリ・サーバーIDを確認してください"
    );
    Ok(())
}
