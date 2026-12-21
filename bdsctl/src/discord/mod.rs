//! Discord HTTP interactions. No gateway connection or stored Bot Token.
mod http;
use crate::state::Record;
use crate::{config::Config, operations, util};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
const CONFIRM_SECONDS: u64 = 60;
const DISPATCH_SECONDS: u64 = 120;
crate::model::text_enum! {
    pub enum Action {
        Restart => "restart",
        Reboot => "reboot",
    }
}
impl Action {
    pub fn unit(self) -> String {
        format!("bds-discord-{self}.service")
    }
    fn label(self) -> &'static str {
        match self {
            Self::Restart => "Minecraftを再起動",
            Self::Reboot => "OSを再起動",
        }
    }
    fn description(self) -> &'static str {
        match self {
            Self::Restart => "Minecraftサーバーを再起動します",
            Self::Reboot => "OSを再起動します",
        }
    }
    fn execute(self, c: &Config) -> Result<()> {
        match self {
            Self::Restart => operations::restart(c),
            Self::Reboot => operations::reboot(c),
        }
    }
}
crate::model::text_enum! {
    pub enum JobPhase {
        Confirm => "confirm",
        Dispatched => "dispatched",
        Cancelled => "cancelled",
    }
}
crate::model::text_enum! {
    pub enum OutcomePhase {
        Running => "running",
        Done => "done",
        Failed => "failed",
        RebootRequested => "reboot-requested",
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub user: String,
    pub kind: Action,
    pub phase: JobPhase,
    pub created: u64,
    pub boot: String,
    #[serde(default)]
    authorization: Option<AuthorizationPolicy>,
}
// Bind a confirmation to the receiver's policy. The root job loads current
// settings independently, including changes the resident receiver has not seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AuthorizationPolicy {
    application_id: String,
    public_key: String,
    guild_id: String,
    allowed_users: Vec<String>,
    allowed_roles: Vec<String>,
}
impl AuthorizationPolicy {
    fn current(c: &Config) -> Self {
        fn ids(values: &[String]) -> Vec<String> {
            let mut values = values.to_vec();
            values.sort();
            values.dedup();
            values
        }
        Self {
            application_id: c.discord.application_id.clone(),
            public_key: c.discord.public_key.clone(),
            guild_id: c.discord.guild_id.clone(),
            allowed_users: ids(&c.discord.allowed_users),
            allowed_roles: ids(&c.discord.allowed_roles),
        }
    }
}
impl Job {
    fn authorized(&self, c: &Config) -> bool {
        c.discord.enabled && self.authorization.as_ref() == Some(&AuthorizationPolicy::current(c))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub id: String,
    pub phase: OutcomePhase,
    pub boot: String,
    pub message: String,
}
fn job_path(c: &Config) -> std::path::PathBuf {
    c.paths.discord_state.join("job.json")
}
const OUTCOME: Record<Outcome> = Record::new("discord-outcome.json", 0o644);
fn save(c: &Config, j: &Job) -> Result<()> {
    util::json(&job_path(c), j, 0o600)
}
fn message(text: &str) -> Value {
    json!({"type":4,"data":{"content":text,"flags":64,"allowed_mentions":{"parse":[]}}})
}
pub fn authorized(c: &Config, v: &Value) -> bool {
    c.discord.enabled
        && v["application_id"].as_str() == Some(&c.discord.application_id)
        && v["guild_id"].as_str() == Some(&c.discord.guild_id)
        && (v["member"]["user"]["id"]
            .as_str()
            .is_some_and(|id| c.discord.allowed_users.iter().any(|x| x == id))
            || v["member"]["roles"].as_array().is_some_and(|roles| {
                roles.iter().any(|r| {
                    r.as_str()
                        .is_some_and(|r| c.discord.allowed_roles.iter().any(|x| x == r))
                })
            }))
}
pub fn signed(key: &str, timestamp: &str, signature: &str, body: &[u8], now: u64) -> bool {
    let Ok(time) = timestamp.parse::<u64>() else {
        return false;
    };
    if now.abs_diff(time) > 300 {
        return false;
    }
    let Ok(key) = hex::decode(key) else {
        return false;
    };
    let Ok(bytes) = <[u8; 32]>::try_from(key) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&bytes) else {
        return false;
    };
    let Ok(sig) = hex::decode(signature) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&sig) else {
        return false;
    };
    let mut content = timestamp.as_bytes().to_vec();
    content.extend_from_slice(body);
    key.verify_strict(&content, &sig).is_ok()
}
fn pending(c: &Config) -> Result<Option<Job>> {
    match fs::read(job_path(c)) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes)
                .context("Discord操作の記録が不正です。管理者が確認してください")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn busy(c: &Config, j: &Job) -> bool {
    if j.phase == JobPhase::Confirm {
        return util::now().saturating_sub(j.created) < CONFIRM_SECONDS;
    }
    if j.phase != JobPhase::Dispatched {
        return false;
    }
    if let Ok(o) = OUTCOME.load(c)
        && o.id == j.id
        && matches!(o.phase, OutcomePhase::Done | OutcomePhase::Failed)
    {
        return false;
    }
    // A reboot that changed the boot ID is complete. Never submit an uncertain job again.
    if j.kind == Action::Reboot && j.boot != util::boot() {
        return false;
    }
    true
}
pub fn handle(c: &Config, v: &Value) -> Result<(Value, Option<Job>)> {
    if v["type"] == 1 {
        return Ok((json!({"type":1}), None));
    }
    if !authorized(c, v) {
        return Ok((message("この操作を実行する権限がありません。"), None));
    }
    if crate::admin::in_maintenance(c) {
        return Ok((
            message("管理者が保守作業中です。終了まで再起動できません。"),
            None,
        ));
    }
    let user = v["member"]["user"]["id"]
        .as_str()
        .context("ユーザーIDがありません")?;
    if v["type"] == 2 {
        let Ok(kind) = v["data"]["name"].as_str().unwrap_or("").parse::<Action>() else {
            return Ok((message("未対応の操作です。"), None));
        };
        if let Some(j) = pending(c)? {
            if busy(c, &j) {
                return Ok((
                    message(
                        "別の確認または操作が進行中です。結果不明の操作は管理者が状態を確認してください。",
                    ),
                    None,
                ));
            }
            if j.phase == JobPhase::Dispatched
                && util::now().saturating_sub(j.created) < c.discord.cooldown_seconds
            {
                return Ok((
                    message("連続操作を防ぐため、しばらく待ってから実行してください。"),
                    None,
                ));
            }
        }
        let j = Job {
            id: util::nonce()?,
            user: user.into(),
            kind,
            phase: JobPhase::Confirm,
            created: util::now(),
            boot: util::boot(),
            authorization: Some(AuthorizationPolicy::current(c)),
        };
        save(c, &j)?;
        let label = kind.label();
        let data = json!({"content":format!("{label}しますか？ 確認は{CONFIRM_SECONDS}秒間有効です。"),"flags":64,"allowed_mentions":{"parse":[]},"components":[{"type":1,"components":[{"type":2,"style":4,"label":"実行","custom_id":format!("bds:{}:yes",j.id)},{"type":2,"style":2,"label":"キャンセル","custom_id":format!("bds:{}:no",j.id)}]}]});
        return Ok((json!({"type":4,"data":data}), None));
    }
    if v["type"] == 3 {
        let Some(mut j) = pending(c)? else {
            return Ok((message("確認が見つかりません。"), None));
        };
        let custom = v["data"]["custom_id"].as_str().unwrap_or("");
        let parts: Vec<_> = custom.split(':').collect();
        if parts.len() != 3
            || parts[0] != "bds"
            || parts[1] != j.id
            || j.user != user
            || j.phase != JobPhase::Confirm
            || util::now().saturating_sub(j.created) >= CONFIRM_SECONDS
            || j.boot != util::boot()
        {
            return Ok((
                message("確認の有効期限が切れているか、実行者が異なります。"),
                None,
            ));
        }
        if !matches!(parts[2], "yes" | "no") {
            return Ok((message("確認内容が不正です。"), None));
        }
        if parts[2] == "yes" && !j.authorized(c) {
            j.phase = JobPhase::Cancelled;
            save(c, &j)?;
            return Ok((
                json!({"type":7,"data":{"content":"認可設定が変更されたため、操作を取り消しました。もう一度コマンドを実行してください。","components":[],"allowed_mentions":{"parse":[]}}}),
                None,
            ));
        }
        j.phase = if parts[2] == "yes" {
            JobPhase::Dispatched
        } else {
            JobPhase::Cancelled
        };
        j.created = util::now();
        save(c, &j)?;
        let launch = (j.phase == JobPhase::Dispatched).then_some(j);
        return Ok((
            json!({"type":7,"data":{"content":if launch.is_some(){"操作を受け付けました。ゲーム内で予告してから実行します。結果は通知チャンネルを確認してください。"}else{"キャンセルしました。"},"components":[],"allowed_mentions":{"parse":[]}}}),
            launch,
        ));
    }
    Ok((message("未対応の操作です。"), None))
}
pub fn serve(c: &Config) -> Result<()> {
    ensure!(c.discord.enabled, "Discord受付が無効です");
    fs::create_dir_all(&c.paths.discord_state)?;
    let _lock = util::Lock::acquire(&c.paths.discord_state.join("receiver.lock"), 0)?;
    let listener = std::net::TcpListener::bind(&c.discord.listen)?;
    supervisor_notify()?;
    let config = std::sync::Arc::new(c.clone());
    let jobs = std::sync::Arc::new(std::sync::Mutex::new(()));
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        use std::sync::atomic::Ordering;
        if connections.load(Ordering::Acquire) >= 4 {
            http::reject(&mut stream, 503);
            continue;
        }
        connections.fetch_add(1, Ordering::AcqRel);
        let permit = ConnectionPermit(connections.clone());
        let config = config.clone();
        let jobs = jobs.clone();
        let accepted = std::time::Instant::now();
        if std::thread::Builder::new()
            .name("interaction".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _permit = permit;
                if let Err(code) = receive(&config, &jobs, &mut stream, accepted) {
                    http::reject(&mut stream, code);
                }
            })
            .is_err()
        {
            eprintln!("Discord受付の処理を開始できませんでした");
        }
    }
    Ok(())
}
struct ConnectionPermit(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}
fn receive(
    c: &Config,
    jobs: &std::sync::Mutex<()>,
    stream: &mut std::net::TcpStream,
    accepted: std::time::Instant,
) -> std::result::Result<(), u16> {
    let request = http::read(stream, accepted + std::time::Duration::from_secs(2))?;
    if !signed(
        &c.discord.public_key,
        &request.timestamp,
        &request.signature,
        &request.body,
        util::now(),
    ) {
        return Err(401);
    }
    let value = serde_json::from_slice::<Value>(&request.body).map_err(|_| 400u16)?;
    // Network reads are parallel, but confirmation/job changes remain serial.
    let (response, launch) = {
        let _guard = jobs.lock().map_err(|_| 500u16)?;
        handle(c, &value).map_err(|_| 500u16)?
    };
    // Dispatch an accepted operation even if its acknowledgement cannot be delivered.
    let _ = http::respond(stream, 200, response.to_string().as_bytes());
    if let Some(j) = launch {
        let unit = j.kind.unit();
        if util::systemctl(&["--no-block", "start", &unit]).is_err() {
            let _ = util::webhook(
                &c.paths.webhook_file,
                "Discord操作を開始できませんでした。権限設定とサービス状態を確認してください。",
            );
        }
    }
    Ok(())
}

fn supervisor_notify() -> Result<()> {
    crate::supervisor::notify("READY=1\nSTATUS=Discord署名検証付き受付を開始しました")
}
pub fn execute(c: &Config, kind: &str) -> Result<()> {
    util::root()?;
    let kind: Action = kind.parse()?;
    execute_job(c, kind, || kind.execute(c))
}
fn execute_job(c: &Config, kind: Action, perform: impl FnOnce() -> Result<()>) -> Result<()> {
    let _lock = util::Lock::acquire(&c.state().join("discord-job.lock"), 0)?;
    let j: Job = util::read_json(&job_path(c))?;
    ensure!(
        j.phase == JobPhase::Dispatched && j.kind == kind && j.boot == util::boot(),
        "実行待ちの操作がありません"
    );
    if OUTCOME.exists(c) {
        let o: Outcome = OUTCOME
            .load(c)
            .context("操作結果の記録が不正です。再実行しません")?;
        ensure!(o.id != j.id, "この操作は既に受け付けています");
    }
    let authorized = j.authorized(c);
    let mut o = Outcome {
        id: j.id,
        phase: OutcomePhase::Running,
        boot: util::boot(),
        message: String::new(),
    };
    let result = if authorized {
        ensure!(
            util::now().saturating_sub(j.created) <= DISPATCH_SECONDS,
            "実行待ちの操作がありません"
        );
        OUTCOME.save(c, &o)?;
        perform()
    } else {
        Err(anyhow::anyhow!(
            "Discord受付が無効か、受付時の認可設定と一致しません"
        ))
    };
    o.phase = if result.is_ok() {
        if kind == Action::Reboot {
            OutcomePhase::RebootRequested
        } else {
            OutcomePhase::Done
        }
    } else {
        OutcomePhase::Failed
    };
    o.message = if !authorized {
        "認可設定が変更されたため、操作を取り消しました。管理者に確認してください。"
    } else if result.is_ok() {
        if kind == Action::Reboot {
            "OS再起動を要求しました。"
        } else {
            "Minecraftの再起動が完了しました。"
        }
    } else {
        "操作に失敗しました。サーバーの状態を確認してください。"
    }
    .into();
    OUTCOME.save(c, &o)?;
    let _ = util::webhook(&c.paths.webhook_file, &o.message);
    result
}
pub fn command_definitions() -> Vec<Value> {
    Action::ALL
        .iter()
        .copied()
        .map(|action| {
            json!({
                "name": action.as_str(), "description": action.description(),
                "type": 1, "default_member_permissions": null, "dm_permission": false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::Read;

    struct JobFixture {
        c: Config,
        request: Value,
        _cleanup: util::CleanupDir,
    }
    impl JobFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("bds-discord-{}", util::nonce().unwrap()));
            let mut c = Config::default();
            c.paths.store = root.join("store");
            c.paths.discord_state = root.join("discord");
            c.paths.webhook_file = root.join("no-webhook");
            c.discord.enabled = true;
            c.discord.application_id = "1".into();
            c.discord.guild_id = "2".into();
            c.discord.public_key =
                hex::encode(SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes());
            c.discord.allowed_users = vec!["4".into()];
            c.discord.allowed_roles = vec!["3".into()];
            let request = json!({"type":2,"application_id":"1","guild_id":"2","member":{"user":{"id":"4"},"roles":[]},"data":{"name":"reboot"}});
            Self {
                c,
                request,
                _cleanup: util::CleanupDir(root),
            }
        }
        fn dispatch(&self) {
            handle(&self.c, &self.request).unwrap();
            let j = pending(&self.c).unwrap().unwrap();
            let mut confirm = self.request.clone();
            confirm["type"] = json!(3);
            confirm["data"] = json!({"custom_id":format!("bds:{}:yes", j.id)});
            assert!(handle(&self.c, &confirm).unwrap().1.is_some());
        }
    }

    #[test]
    fn authorization_changes_never_execute_and_record_a_final_result() {
        for kind in Action::ALL {
            for change in ["disabled", "user", "role", "application", "guild", "key"] {
                let mut f = JobFixture::new();
                f.request["data"]["name"] = json!(kind.as_str());
                if change == "role" {
                    f.c.discord.allowed_users.clear();
                    f.request["member"]["roles"] = json!(["3"]);
                }
                f.dispatch();
                let mut current = f.c.clone();
                match change {
                    "disabled" => current.discord.enabled = false,
                    "user" => current.discord.allowed_users = vec!["5".into()],
                    "role" => current.discord.allowed_roles = vec!["5".into()],
                    "application" => current.discord.application_id = "5".into(),
                    "guild" => current.discord.guild_id = "5".into(),
                    "key" => {
                        current.discord.public_key =
                            hex::encode(SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes())
                    }
                    _ => unreachable!(),
                }
                let path = current.paths.store.parent().unwrap().join("current.toml");
                fs::write(&path, toml::to_string(&current).unwrap()).unwrap();
                let current = Config::load_isolated(&path).unwrap();
                let invoked = std::cell::Cell::new(false);
                let result = execute_job(&current, *kind, || {
                    invoked.set(true);
                    Ok(())
                });
                assert!(!invoked.get(), "{change}: revoked request reached {kind}");
                assert!(result.is_err());
                assert_eq!(OUTCOME.load(&current).unwrap().phase, OutcomePhase::Failed);
                assert!(!busy(&current, &pending(&current).unwrap().unwrap()));
                assert!(execute_job(&f.c, *kind, || panic!("rejected job was replayed")).is_err());
            }
        }
    }

    #[test]
    fn unchanged_user_or_role_authorization_executes_only_once() {
        for kind in Action::ALL {
            for by_role in [false, true] {
                let mut f = JobFixture::new();
                f.request["data"]["name"] = json!(kind.as_str());
                if by_role {
                    f.c.discord.allowed_users.clear();
                    f.request["member"]["roles"] = json!(["3"]);
                } else {
                    f.c.discord.allowed_users.push("5".into());
                }
                f.dispatch();
                let mut current = f.c.clone();
                current.discord.allowed_users.reverse();
                current.discord.allowed_roles.push("3".into());
                current.discord.cooldown_seconds += 1;
                current.discord.listen = "127.0.0.1:8766".into();
                execute_job(&current, *kind, || Ok(())).unwrap();
                assert_eq!(
                    OUTCOME.load(&current).unwrap().phase,
                    if *kind == Action::Reboot {
                        OutcomePhase::RebootRequested
                    } else {
                        OutcomePhase::Done
                    }
                );
                assert!(execute_job(&current, *kind, || panic!("job executed twice")).is_err());
            }
        }
    }

    #[test]
    fn legacy_job_without_authorization_is_rejected_without_blocking_new_jobs() {
        let f = JobFixture::new();
        f.dispatch();
        let mut legacy: Value = util::read_json(&job_path(&f.c)).unwrap();
        legacy.as_object_mut().unwrap().remove("authorization");
        legacy["created"] = json!(0);
        util::json(&job_path(&f.c), &legacy, 0o600).unwrap();
        assert!(execute_job(&f.c, Action::Reboot, || panic!("legacy job executed")).is_err());
        assert_eq!(OUTCOME.load(&f.c).unwrap().phase, OutcomePhase::Failed);
        // A known rejection still uses the ordinary cooldown, then permits a new confirmation.
        let mut current = f.c.clone();
        current.discord.cooldown_seconds = 0;
        let (prompt, launch) = handle(&current, &f.request).unwrap();
        assert!(launch.is_none());
        assert!(prompt["data"]["components"].is_array());
    }

    #[test]
    fn authorization_change_cannot_replace_an_uncertain_execution_receipt() {
        let mut f = JobFixture::new();
        f.dispatch();
        let j = pending(&f.c).unwrap().unwrap();
        let running = Outcome {
            id: j.id,
            phase: OutcomePhase::Running,
            boot: util::boot(),
            message: String::new(),
        };
        OUTCOME.save(&f.c, &running).unwrap();
        f.c.discord.enabled = false;
        assert!(execute_job(&f.c, Action::Reboot, || panic!("uncertain job replayed")).is_err());
        assert_eq!(OUTCOME.load(&f.c).unwrap().phase, OutcomePhase::Running);
        assert!(busy(&f.c, &pending(&f.c).unwrap().unwrap()));
    }

    #[test]
    fn changed_policy_cancels_a_confirmation_and_disabled_receiver_rejects_commands() {
        let mut f = JobFixture::new();
        handle(&f.c, &f.request).unwrap();
        let j = pending(&f.c).unwrap().unwrap();
        f.c.discord.allowed_users.push("5".into());
        let mut confirm = f.request.clone();
        confirm["type"] = json!(3);
        confirm["data"] = json!({"custom_id":format!("bds:{}:yes", j.id)});
        assert!(handle(&f.c, &confirm).unwrap().1.is_none());
        assert_eq!(pending(&f.c).unwrap().unwrap().phase, JobPhase::Cancelled);
        f.c.discord.enabled = false;
        assert!(!authorized(&f.c, &f.request));
        let (reply, launch) = handle(&f.c, &f.request).unwrap();
        assert!(launch.is_none());
        assert!(reply["data"]["components"].is_null());
        assert_eq!(pending(&f.c).unwrap().unwrap().phase, JobPhase::Cancelled);
    }
    #[test]
    fn signatures() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let body = b"{\"type\":1}";
        let t = "1000";
        let mut m = t.as_bytes().to_vec();
        m.extend_from_slice(body);
        let signature = hex::encode(key.sign(&m).to_bytes());
        let public = hex::encode(key.verifying_key().to_bytes());
        assert!(signed(&public, t, &signature, body, 1000));
        assert!(!signed(&public, t, &signature, b"changed", 1000));
        assert!(!signed(&public, t, &signature, body, 1301));
    }
    #[test]
    fn authorization() {
        let mut c = Config::default();
        c.discord.enabled = true;
        c.discord.application_id = "1".into();
        c.discord.guild_id = "2".into();
        c.discord.allowed_roles = vec!["3".into()];
        let mut v =
            json!({"application_id":"1","guild_id":"2","member":{"user":{"id":"4"},"roles":["3"]}});
        assert!(authorized(&c, &v));
        v["guild_id"] = json!("9");
        assert!(!authorized(&c, &v));
    }
    #[test]
    fn signed_ping_is_served_over_http() {
        use std::{
            io::Write,
            net::{TcpListener, TcpStream},
            sync::Mutex,
            time::Instant,
        };
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut c = Config::default();
        c.discord.public_key = hex::encode(key.verifying_key().to_bytes());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let worker = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            receive(&c, &Mutex::new(()), &mut stream, Instant::now()).unwrap();
        });
        let body = b"{\"type\":1}";
        let timestamp = util::now().to_string();
        let mut content = timestamp.as_bytes().to_vec();
        content.extend_from_slice(body);
        let signature = hex::encode(key.sign(&content).to_bytes());
        write!(client, "POST /interactions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nX-Signature-Timestamp: {timestamp}\r\nX-Signature-Ed25519: {signature}\r\n\r\n", body.len()).unwrap();
        client.write_all(body).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        worker.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, "{\"type\":1}");
    }
}
