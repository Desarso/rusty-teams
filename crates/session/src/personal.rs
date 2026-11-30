//! Personal (consumer) Microsoft accounts: Teams Free at `teams.live.com`.
//!
//! The work client talks to `teams.cloud.microsoft/api/{service}/{region}/...` with an Entra bearer.
//! Teams Free serves the same services under `teams.live.com/api/{service}/...` and authenticates
//! chat service calls with a Skype token instead of a bearer:
//!
//! - chat service: `authentication: skypetoken=...`
//! - middle tier, presence: `Authorization: Bearer <mtsvc.fl token>` plus `x-skypetoken`
//! - CSA: `x-skypetoken` only
//!
//! The Skype token comes from `teams.live.com/api/auth/v2.0/authz/consumer`, posted with a bearer for
//! `auth.fl.teams.microsoft.com`. Both bearers come out of the page's MSAL cache like every other token.
//! In personal mode [`crate::Session`] rewrites each request to its Teams Free address and attaches
//! these credentials itself, so the services above need no change.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use crate::request::Request;
use crate::scope::Scope;

pub const PERSONAL_ORIGIN: &str = "https://teams.live.com";
pub const PERSONAL_START_URL: &str = "https://teams.live.com/v2/";
pub const PERSONAL_PARK_URL: &str = "https://teams.live.com/robots.txt";
const CLIENT_VERSION: &str = "1415/26101516646";
const CHATSVC: &str = "https://teams.live.com/api/chatsvc/consumer/v1/";
const WORK_ORIGINS: [&str; 2] = [
    "https://teams.cloud.microsoft",
    "https://teams.microsoft.com",
];
/// The bearers are opaque MSA tickets; their expiry comes from the MSAL cache entry. Without one, assume this.
const BEARER_FALLBACK_LIFETIME: Duration = Duration::from_secs(30 * 60);
/// Tokens are renewed this long before they expire, so a request never races the expiry.
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);
/// A cached bearer with less left than this is replaced by a refresh grant: a full ~8 hour token lets the
/// browser stay stopped for most of a working day.
pub(crate) const BEARER_MIN_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// Answers `{token, expiresOn}` (seconds since the epoch) for the page's `token`, from the MSAL cache entry
/// or the fetch script's own refresh cache.
pub(crate) const BEARER_BODY: &str = r#"
let expiresOn = null;
for (let index = 0; index < localStorage.length && !expiresOn; index++) {
  try {
    const entry = JSON.parse(localStorage.getItem(localStorage.key(index)));
    if (entry && entry.secret === token && entry.expiresOn) expiresOn = Number(entry.expiresOn);
  } catch (error) {}
}
if (!expiresOn) {
  const refreshed = Object.values(window.__rustyTeamsTokens || {}).find((entry) => entry.token === token);
  if (refreshed) expiresOn = Math.floor(refreshed.expires / 1000);
}
return {token, expiresOn};
"#;

/// Process-wide: every session of the app shares the consumer credentials, so the browser is asked once.
pub(crate) static CREDENTIALS: std::sync::LazyLock<
    std::sync::Arc<tokio::sync::Mutex<CredentialCache>>,
> = std::sync::LazyLock::new(Default::default);

/// How long until `expires_on` (seconds since the epoch), or `None` without a usable expiry.
pub(crate) fn lifetime_left(expires_on: Option<u64>) -> Option<Duration> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    expires_on?.checked_sub(now).map(Duration::from_secs)
}

/// Whether a work-client token request has a Teams Free counterpart. The rest answer locally,
/// so features Teams Free lacks never start the browser.
/// `TEAMS_PERSONAL_TOKEN_TTL` (seconds) shortens how long tokens are kept, to exercise the browser restart.
fn capped(usable: Duration) -> Duration {
    std::env::var("TEAMS_PERSONAL_TOKEN_TTL")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map_or(usable, |seconds| usable.min(Duration::from_secs(seconds)))
}

pub(crate) fn is_personal_scope(scope: &Scope) -> bool {
    *scope == auth_scope() || *scope == mt_scope()
}

/// Answers `{skypetoken, expiresIn}` for the page's `token` (an `auth.fl` bearer).
pub(crate) const AUTHZ_BODY: &str = r#"
const response = await fetch('https://teams.live.com/api/auth/v2.0/authz/consumer', {method: 'POST', headers: {
  Authorization: 'Bearer ' + token, 'ms-teams-authz-type': 'TokenRefresh',
  'x-ms-client-type': 'web', 'x-ms-client-version': args.clientVersion}});
if (!response.ok) return {status: response.status};
const answer = await response.json();
const skype = answer.skypeToken || {};
return {status: response.status, skypetoken: skype.skypetoken, expiresIn: skype.expiresIn, skypeid: skype.skypeid};
"#;

static PERSONAL: AtomicBool = AtomicBool::new(false);

/// Switches every session and browser in this process to Teams Free. Call before the browser starts.
pub fn set_personal_account(personal: bool) {
    PERSONAL.store(personal, Ordering::SeqCst);
}

pub fn personal_account() -> bool {
    PERSONAL.load(Ordering::SeqCst)
}

const ORGID_PREFIX: &str = "8:orgid:";
const PERSON_PREFIX: &str = "8:";

/// The user id of a person MRI. Work: `8:orgid:<id>` gives `<id>`. Teams Free ids come in several shapes
/// (`8:live:.cid.<hex>`, `8:live:<name>`, legacy `8:<skype name>`), so everything after `8:` is the id there.
pub fn mri_user_id(mri: &str) -> Option<&str> {
    if let Some(id) = mri.strip_prefix(ORGID_PREFIX) {
        return Some(id);
    }
    if personal_account() {
        return mri.strip_prefix(PERSON_PREFIX).filter(|id| !id.is_empty());
    }
    None
}

/// The MRI of a user id, the inverse of [`mri_user_id`].
pub fn user_mri(user_id: &str) -> String {
    if personal_account() {
        if user_id.starts_with(PERSON_PREFIX) {
            user_id.to_owned()
        } else {
            format!("{PERSON_PREFIX}{user_id}")
        }
    } else {
        format!("{ORGID_PREFIX}{user_id}")
    }
}

pub(crate) fn auth_scope() -> Scope {
    Scope::new(
        "https://auth.fl.teams.microsoft.com",
        "teams.auth.readwrite",
    )
}

pub(crate) fn mt_scope() -> Scope {
    Scope::new("https://mtsvc.fl.teams.microsoft.com", "teams.mt.readwrite")
}

pub(crate) fn client_version() -> &'static str {
    CLIENT_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    /// Chat service: Skype token in the `authentication` header.
    Skype,
    /// Middle tier and presence: MT bearer plus `x-skypetoken`.
    Bearer,
    /// CSA: `x-skypetoken` alone.
    SkypeHeader,
    /// Calling (flightproxy, relay tokens): `X-Skypetoken`, without the work tenant's routing headers.
    Calling,
}

/// The Teams Free address of a work-client URL and the credential it takes, or `None` when Teams Free has no such service.
pub(crate) fn route(url: &str) -> Option<(String, Credential)> {
    if let Some(rest) = url.strip_prefix("https://msgapi.teams.live.com/v1/") {
        return Some((format!("{CHATSVC}{rest}"), Credential::Skype));
    }
    if url.starts_with("https://contacts.skype.com/contacts/") {
        return Some((url.to_owned(), Credential::SkypeHeader));
    }
    if url.starts_with("https://edge.skype.com/registrar/") {
        return Some((url.to_owned(), Credential::SkypeHeader));
    }
    if let Some(path) = url.strip_prefix(PERSONAL_ORIGIN) {
        return personal_path(path).map(|credential| (url.to_owned(), credential));
    }
    if let Some(rest) = ng_msg_rest(url) {
        return Some((format!("{CHATSVC}{rest}"), Credential::Skype));
    }
    if let Some(routed) = calling_route(url) {
        return Some((routed, Credential::Calling));
    }
    let path = WORK_ORIGINS
        .iter()
        .find_map(|origin| url.strip_prefix(origin))?;
    if url.starts_with("https://teams.microsoft.com/registrar/") {
        // The calling endpoint registers here, as Teams Free does.
        return Some((url.to_owned(), Credential::Calling));
    }
    if let Some(rest) = path.strip_prefix("/registrar/") {
        return Some((
            format!("https://edge.skype.com/registrar/{rest}"),
            Credential::SkypeHeader,
        ));
    }
    let rest = path.strip_prefix("/api/")?;
    let (service, rest) = rest.split_once('/')?;
    let (_region, rest) = rest.split_once('/')?;
    match service {
        "chatsvc" => {
            let rest = rest
                .strip_prefix("v1/")
                .or_else(|| rest.strip_prefix("v1?"))?;
            Some((format!("{CHATSVC}{rest}"), Credential::Skype))
        }
        "mt" | "nss" => Some((
            format!("{PERSONAL_ORIGIN}/api/{service}/{rest}"),
            Credential::Bearer,
        )),
        "csa" => Some((
            format!("{PERSONAL_ORIGIN}/api/csa/{rest}"),
            Credential::SkypeHeader,
        )),
        _ => None,
    }
}

/// Teams Free calls go through the consumer flightproxy (`cp` in place of the work `ep`).
const PERSONAL_FLIGHTPROXY: &str = "https://api.flightproxy.skype.com/api/v2";
const PERSONAL_RELAY_TOKENS: &str = "https://edge.skype.com/trap/tokens";

fn calling_route(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let flightproxy = host.ends_with(".flightproxy.teams.microsoft.com")
        || host.ends_with(".flightproxy.skype.com");
    if flightproxy
        && host
            .split('.')
            .next()
            .is_some_and(|label| label.starts_with("api"))
    {
        let path = path.strip_prefix("/api/v2")?;
        if let Some(query) = path
            .strip_prefix("/epconv")
            .or(path.strip_prefix("/cpconv"))
        {
            return Some(format!("{PERSONAL_FLIGHTPROXY}/cpconv{query}"));
        }
        let backend = path.strip_prefix("/ep/").or(path.strip_prefix("/cp/"))?;
        return Some(format!("{PERSONAL_FLIGHTPROXY}/cp/{backend}"));
    }
    let work_origin = matches!(host, "teams.microsoft.com" | "teams.cloud.microsoft");
    if work_origin && (path == "/trap/tokens" || path.starts_with("/trap/tokens?")) {
        return Some(format!(
            "{PERSONAL_RELAY_TOKENS}{}",
            &path["/trap/tokens".len()..]
        ));
    }
    None
}

fn personal_path(path: &str) -> Option<Credential> {
    if path.starts_with("/api/chatsvc/") {
        Some(Credential::Skype)
    } else if path.starts_with("/api/csa/") {
        Some(Credential::SkypeHeader)
    } else if ["/api/mt/", "/api/nss/", "/api/groups/", "/ups/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
    {
        Some(Credential::Bearer)
    } else {
        None
    }
}

/// `https://<region>.ng.msg.teams.microsoft.com/v1/<rest>` (chat service links in answers).
fn ng_msg_rest(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let (host, rest) = rest.split_once('/')?;
    (host.ends_with(".ng.msg.teams.microsoft.com") || host.ends_with(".msg.teams.microsoft.com"))
        .then_some(())?;
    rest.strip_prefix("v1/")
}

/// Graph `/me` (the app's identity and connection check) answered from the middle tier profile.
pub(crate) fn graph_me_route(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://graph.microsoft.com/v1.0/me")?;
    (rest.is_empty() || rest.starts_with('?'))
        .then(|| format!("{PERSONAL_ORIGIN}/api/mt/beta/users/me/?skypeTeamsInfo=true"))
}

/// The Graph user for a middle tier `users/me` answer. The id is the MRI without `8:`, as [`mri_user_id`] gives it.
pub(crate) fn graph_me_body(answer: &serde_json::Value) -> serde_json::Value {
    let profile = answer.get("value").unwrap_or(answer);
    let text = |key: &str| profile.get(key).and_then(serde_json::Value::as_str);
    let mri = text("mri").unwrap_or_default();
    let id = mri.strip_prefix(PERSON_PREFIX).unwrap_or(mri);
    let mail = text("email");
    serde_json::json!({
        "id": id,
        "displayName": text("displayName"),
        "mail": mail,
        "userPrincipalName": mail.or(text("userPrincipalName")),
    })
}

#[derive(Clone)]
pub(crate) struct PersonalCredentials {
    pub skype: String,
    pub bearer: String,
}

#[derive(Default)]
pub(crate) struct CredentialCache {
    skype: Option<(String, Instant)>,
    bearer: Option<(String, Instant)>,
}

impl CredentialCache {
    pub fn skype(&self) -> Option<String> {
        self.skype
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(token, _)| token.clone())
    }

    pub fn bearer(&self) -> Option<String> {
        self.bearer
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(token, _)| token.clone())
    }

    pub fn store_skype(&mut self, token: String, expires_in: Duration) {
        let usable = capped(expires_in.saturating_sub(TOKEN_MARGIN));
        self.skype = Some((token, Instant::now() + usable));
    }

    /// `lifetime` is what is left of the token; `None` when the cache entry had no expiry.
    pub fn store_bearer(&mut self, token: String, lifetime: Option<Duration>) {
        let usable = capped(lifetime.map_or(BEARER_FALLBACK_LIFETIME, |left| {
            left.saturating_sub(TOKEN_MARGIN)
        }));
        self.bearer = Some((token, Instant::now() + usable));
    }

    pub fn clear(&mut self) {
        *self = CredentialCache::default();
    }
}

/// The request at its Teams Free address with the credential headers set; sent without the app's own bearer.
pub(crate) fn rewrite(
    request: &Request,
    url: String,
    credential: Credential,
    credentials: &PersonalCredentials,
) -> Request {
    let mut headers: Vec<(String, String)> = request
        .headers
        .iter()
        .filter(|(name, _)| {
            !["authorization", "authentication", "x-skypetoken", "origin"]
                .iter()
                .any(|blocked| name.eq_ignore_ascii_case(blocked))
        })
        .cloned()
        .collect();
    headers.push(("Origin".into(), PERSONAL_ORIGIN.into()));
    headers.push(("Referer".into(), PERSONAL_START_URL.into()));
    headers.push(("x-ms-client-type".into(), "web".into()));
    headers.push(("x-ms-client-version".into(), CLIENT_VERSION.into()));
    match credential {
        Credential::Skype => {
            headers.push((
                "authentication".into(),
                format!("skypetoken={}", credentials.skype),
            ));
            headers.push(("ms-ic3-product".into(), "tfl".into()));
            headers.push(("ms-ic3-additional-product".into(), "Sfl".into()));
            headers.push(("behavioroverride".into(), "redirectAs404".into()));
        }
        Credential::Bearer => {
            headers.push((
                "Authorization".into(),
                format!("Bearer {}", credentials.bearer),
            ));
            headers.push(("x-skypetoken".into(), credentials.skype.clone()));
        }
        Credential::SkypeHeader => {
            headers.push(("x-skypetoken".into(), credentials.skype.clone()));
        }
        Credential::Calling => {
            headers.retain(|(name, _)| {
                ![
                    "ms-teams-region",
                    "ms-teams-partition",
                    "x-ms-client-type",
                    "x-ms-client-version",
                ]
                .iter()
                .any(|work_only| name.eq_ignore_ascii_case(work_only))
            });
            headers.push(("X-Skypetoken".into(), credentials.skype.clone()));
        }
    }
    Request {
        url,
        headers,
        anonymous: true,
        ..request.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_service_moves_to_the_consumer_front() {
        assert_eq!(
            route(
                "https://teams.cloud.microsoft/api/chatsvc/emea/v1/users/ME/conversations?view=x"
            ),
            Some((
                "https://teams.live.com/api/chatsvc/consumer/v1/users/ME/conversations?view=x"
                    .into(),
                Credential::Skype
            ))
        );
        assert_eq!(
            route("https://msgapi.teams.live.com/v1/users/ME/conversations/19:a@thread.v2/messages"),
            Some((
                "https://teams.live.com/api/chatsvc/consumer/v1/users/ME/conversations/19:a@thread.v2/messages".into(),
                Credential::Skype
            ))
        );
        assert_eq!(
            route("https://amer.ng.msg.teams.microsoft.com/v1/users/ME/properties"),
            Some((
                "https://teams.live.com/api/chatsvc/consumer/v1/users/ME/properties".into(),
                Credential::Skype
            ))
        );
    }

    #[test]
    fn middle_tier_and_csa_drop_the_region() {
        assert_eq!(
            route("https://teams.cloud.microsoft/api/mt/amer/beta/users/me/"),
            Some((
                "https://teams.live.com/api/mt/beta/users/me/".into(),
                Credential::Bearer
            ))
        );
        assert_eq!(
            route("https://teams.cloud.microsoft/api/csa/emea/api/v3/teams/users/me/updates"),
            Some((
                "https://teams.live.com/api/csa/api/v3/teams/users/me/updates".into(),
                Credential::SkypeHeader
            ))
        );
    }

    #[test]
    fn registrar_moves_to_the_consumer_edge() {
        assert_eq!(
            route("https://teams.cloud.microsoft/registrar/prod/V2/registrations/ep-1"),
            Some((
                "https://edge.skype.com/registrar/prod/V2/registrations/ep-1".into(),
                Credential::SkypeHeader
            ))
        );
    }

    #[test]
    fn services_teams_free_lacks_have_no_route() {
        assert_eq!(route("https://graph.microsoft.com/v1.0/me"), None);
        assert_eq!(route("https://teams.cloud.microsoft/robots.txt"), None);
        assert_eq!(route("https://teams.live.com/v2/"), None);
    }

    #[test]
    fn graph_me_comes_from_the_middle_tier_profile() {
        assert_eq!(
            graph_me_route("https://graph.microsoft.com/v1.0/me?$select=id,displayName").as_deref(),
            Some("https://teams.live.com/api/mt/beta/users/me/?skypeTeamsInfo=true")
        );
        assert_eq!(
            graph_me_route("https://graph.microsoft.com/v1.0/me/mailboxSettings"),
            None
        );
        let body = graph_me_body(&serde_json::json!({"value": {
            "mri": "8:live:.cid.48cd", "displayName": "Ann", "email": "ann@example.com"}}));
        assert_eq!(body["id"], "live:.cid.48cd");
        assert_eq!(body["userPrincipalName"], "ann@example.com");
    }

    #[test]
    fn calls_go_through_the_consumer_flightproxy() {
        let route_of = |url: &str| {
            route(url).map(|(url, credential)| (url, credential == Credential::Calling))
        };
        assert_eq!(
            route_of("https://api-emea.flightproxy.teams.microsoft.com/api/v2/epconv"),
            Some((
                "https://api.flightproxy.skype.com/api/v2/cpconv".into(),
                true
            ))
        );
        assert_eq!(
            route_of("https://api.flightproxy.teams.microsoft.com/api/v2/ep/cc-usea-02-prod-aks.cc.skype.com/cc/v1/incoming/1/t/2/accept?i=3"),
            Some(("https://api.flightproxy.skype.com/api/v2/cp/cc-usea-02-prod-aks.cc.skype.com/cc/v1/incoming/1/t/2/accept?i=3".into(), true))
        );
        assert_eq!(
            route_of("https://teams.microsoft.com/trap/tokens"),
            Some(("https://edge.skype.com/trap/tokens".into(), true))
        );
        assert_eq!(
            route_of("https://evil.flightproxy.teams.microsoft.com.example/api/v2/epconv"),
            None
        );
    }

    #[test]
    fn rewrite_replaces_credentials_and_marks_anonymous() {
        let request = Request {
            headers: vec![("Authorization".into(), "Bearer work".into())],
            ..Request::get("https://teams.cloud.microsoft/api/chatsvc/emea/v1/users/ME")
        };
        let (url, credential) = route(&request.url).unwrap();
        let credentials = PersonalCredentials {
            skype: "S".into(),
            bearer: "B".into(),
        };
        let rewritten = rewrite(&request, url, credential, &credentials);
        assert!(rewritten.anonymous);
        assert!(
            rewritten
                .headers
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("authorization"))
        );
        assert!(
            rewritten
                .headers
                .contains(&("authentication".into(), "skypetoken=S".into()))
        );
    }
}
