//! The stand-in for a ChatGPT login file. The gateway swaps in the real tokens on the way out, but
//! the Codex program reads the account id from the file itself, so that has to be right.
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use jsrt::json::{parse, stringify, stringify_pretty};
use jsrt::regex::{self, Regex};
use jsrt::{Map, Value};
use std::sync::LazyLock;

const STUB_ID: &str = "onecli-managed";
const AUTH_CLAIMS: &str = "https://api.openai.com/auth";

fn is_account_id(id: &str) -> bool {
    static ACCOUNT: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^[A-Za-z0-9_-]{1,128}$", ""));
    regex::test(&ACCOUNT, id)
}

/// The file, if it is a ChatGPT login.
fn login(content: &str) -> Option<Value> {
    parse(content).ok().filter(|auth| auth["auth_mode"] == "chatgpt" && auth["tokens"].is_object())
}

/// ts: src/gateway-providers/onecli-chatgpt-stub.ts#stubNeedsAccountId
pub fn needs_account_id(content: &str) -> bool {
    login(content).is_some_and(|auth| auth["tokens"]["account_id"] == STUB_ID)
}

/// Change the account's part of the id token, which says who signed in. Its signature no longer
/// fits, but nobody checks that on a stand-in.
fn edit_claims(auth: &mut Value, edit: impl FnOnce(&mut Map<String, Value>) -> bool) -> bool {
    let token = auth["tokens"]["id_token"].as_str().unwrap_or_default();
    let [header, claims, signature] = token.split('.').collect::<Vec<_>>()[..] else { return false };
    let decoded = BASE64_URL_SAFE_NO_PAD.decode(claims.trim_end_matches('=')).ok();
    let Some(mut claims) = decoded.and_then(|bytes| parse(&String::from_utf8_lossy(&bytes)).ok()) else {
        return false;
    };
    if !claims.get_mut(AUTH_CLAIMS).and_then(Value::as_object_mut).is_some_and(edit) {
        return false;
    }
    let token = format!("{header}.{}.{signature}", BASE64_URL_SAFE_NO_PAD.encode(stringify(&claims)));
    auth["tokens"]["id_token"] = token.into();
    true
}

/// ts: src/gateway-providers/onecli-chatgpt-stub.ts#withAccountId
pub fn with_account_id(content: &str, account: &str) -> String {
    let stub = login(content).filter(|auth| is_account_id(account) && auth["tokens"]["account_id"] == STUB_ID);
    let Some(mut auth) = stub else { return content.into() };
    auth["tokens"]["account_id"] = account.into();
    edit_claims(&mut auth, |claims| {
        let is_stub = claims.get("chatgpt_account_id").is_some_and(|id| id == STUB_ID);
        if is_stub {
            claims.insert("chatgpt_account_id".into(), account.into());
        }
        is_stub
    });
    stringify_pretty(&auth, 2)
}

/// ts: src/gateway-providers/onecli-chatgpt-stub.ts#withoutPlanClaim
///
/// The stand-in names a plan nobody checked, and Codex would hide the models that plan lacks.
pub fn without_plan_claim(content: &str) -> String {
    let Some(mut auth) = login(content) else { return content.into() };
    let dropped = edit_claims(&mut auth, |claims| {
        claims.get("chatgpt_user_id").is_some_and(|id| id == STUB_ID)
            && claims.shift_remove("chatgpt_plan_type").is_some()
    });
    if dropped { stringify_pretty(&auth, 2) } else { content.into() }
}

/// ts: src/gateway-providers/onecli-chatgpt-stub.ts#storedAccountId
///
/// The account of the one stored login, and how many there are. With several, which one the
/// gateway would use is a guess.
pub fn stored_account_id(secrets: &Value) -> (Option<String>, usize) {
    let is_login = |secret: &&Value| secret["type"] == "openai" && secret["metadata"]["authMode"] == "oauth";
    let logins: Vec<_> = secrets.as_array().into_iter().flatten().filter(is_login).collect();
    let accounts = logins.iter().map(|secret| secret["metadata"]["accountId"].as_str().filter(|id| is_account_id(id)));
    let accounts: Option<Vec<&str>> = accounts.collect();
    let same = accounts.filter(|ids| ids.windows(2).all(|pair| pair[0] == pair[1]));
    (same.and_then(|ids| ids.first().map(|id| id.to_string())), logins.len())
}
