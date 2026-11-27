use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use chatsvc::{ChatListing, UserProfile, UserProfiles};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use graph::{Chat, Member, Message};
use serde_json::Value;
use session::Session;

use super::chat::{
    NativeMember, aggregator_members, chat_type, graph_chat, graph_chat_from_aggregator,
    graph_member, is_team_thread, one_on_one_ids, thread_members,
};
use super::message::graph_message;
use crate::error::{Error, Result};
use crate::remote::{ChatsPage, RemotePage};

const THREADS_IN_FLIGHT: usize = 6;
const OLDER_PAGE_MARKER: &str = "chatsvc:older";

/// Profiles looked up so far; `None` when the directory does not know the id, such as a bot.
static PROFILES: LazyLock<Mutex<HashMap<String, Option<UserProfile>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static EXTERNAL: LazyLock<Mutex<HashMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TENANTS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Thread members by chat, kept while the thread's roster version stays the same.
static ROSTERS: LazyLock<Mutex<HashMap<String, (String, Vec<NativeMember>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Chats, members and messages read from the Teams chat service instead of Graph.
pub struct NativeChats<'a> {
    session: &'a Session,
}

impl<'a> NativeChats<'a> {
    pub fn new(session: &'a Session) -> Self {
        NativeChats { session }
    }

    pub async fn first_page(&self, page_size: usize) -> Result<ChatsPage> {
        let url = ChatListing::new(self.session).first_page_url(page_size);
        self.page(&url).await
    }

    pub async fn page(&self, url: &str) -> Result<ChatsPage> {
        let listing = ChatListing::new(self.session);
        let page = listing.page(url).await?;
        let conversations: Vec<&Value> = page
            .conversations
            .iter()
            .filter(|conversation| chat_type(conversation).is_some())
            .collect();
        let keys: Vec<(String, String)> = conversations
            .iter()
            .map(|conversation| {
                (
                    conversation["id"].as_str().unwrap_or_default().to_owned(),
                    conversation["threadProperties"]["rosterVersion"].to_string(),
                )
            })
            .collect();
        let rosters: Vec<Vec<NativeMember>> = stream::iter(keys)
            .map(|(chat_id, version)| self.roster(&listing, chat_id, version))
            .buffered(THREADS_IN_FLIGHT)
            .collect()
            .await;
        let user_ids: Vec<String> = rosters
            .iter()
            .flatten()
            .map(|member| member.user_id.clone())
            .collect();
        self.learn_profiles(&user_ids).await;
        let personal = session::personal_account();
        if personal {
            learn_personal_contacts(self.session).await;
            let unnamed: Vec<String> = conversations
                .iter()
                .zip(&rosters)
                .filter(|(_, roster)| roster.iter().any(|member| unnamed(member)))
                .filter_map(|(conversation, _)| conversation["id"].as_str().map(str::to_owned))
                .collect();
            stream::iter(unnamed)
                .map(|chat_id| learn_sender_names(&listing, chat_id))
                .buffer_unordered(THREADS_IN_FLIGHT)
                .collect::<Vec<()>>()
                .await;
        }
        let items = conversations
            .into_iter()
            .zip(rosters)
            .filter_map(|(conversation, roster)| {
                graph_chat(conversation, self.named(roster, !personal))
            })
            .collect();
        Ok(ChatsPage {
            items,
            next_link: page.next_url,
        })
    }

    pub async fn chat(&self, chat_id: &str) -> Result<Chat> {
        let chat = chatsvc::aggregator_chat(self.session, chat_id).await?;
        if is_team_thread(&chat) {
            return Err(Error::UnknownConversation(chat_id.to_owned()));
        }
        let mut members = aggregator_members(&chat);
        let user_ids: Vec<String> = members
            .iter()
            .map(|member| member.user_id.clone())
            .collect();
        self.learn_profiles(&user_ids).await;
        for member in &mut members {
            if member.name.is_none() {
                member.name = profile_name(&member.user_id);
            }
        }
        let members = members
            .iter()
            .map(|member| graph_member(member, profile_email(&member.user_id).as_deref()))
            .collect();
        graph_chat_from_aggregator(&chat, members)
            .ok_or_else(|| Error::Unsupported("a chat the chat service aggregator cannot describe"))
    }

    /// A chat just created here, before the chat service lists it.
    pub async fn created_chat(
        &self,
        chat_id: &str,
        kind: &str,
        topic: Option<&str>,
        user_ids: &[String],
    ) -> Result<Chat> {
        self.learn_profiles(user_ids).await;
        let members: Vec<NativeMember> = user_ids
            .iter()
            .map(|user_id| NativeMember {
                user_id: user_id.clone(),
                owner: kind != "oneOnOne",
                name: None,
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": chat_id,
            "topic": topic,
            "chatType": kind,
            "createdDateTime": Utc::now().to_rfc3339(),
            "members": self.named(members, false),
        }))
        .map_err(|_| Error::Unsupported("a new chat without a Graph shape"))
    }

    pub async fn members(&self, chat_id: &str) -> Result<Vec<Member>> {
        let listing = ChatListing::new(self.session);
        let thread = listing.thread(chat_id).await?;
        let members = thread_members(&thread);
        let user_ids: Vec<String> = members
            .iter()
            .map(|member| member.user_id.clone())
            .collect();
        self.learn_profiles(&user_ids).await;
        let named = self.named(members, false);
        Ok(named
            .into_iter()
            .filter_map(|member| serde_json::from_value(member).ok())
            .collect())
    }

    pub async fn messages(
        &self,
        chat_id: &str,
        before: Option<DateTime<Utc>>,
        page_size: usize,
    ) -> Result<RemotePage> {
        let page = ChatListing::new(self.session)
            .messages(
                chat_id,
                before.map(|time| time.timestamp_millis()),
                page_size,
            )
            .await?;
        Ok(RemotePage {
            items: page
                .messages
                .iter()
                .filter_map(|message| graph_message(chat_id, message))
                .collect(),
            next_link: page.has_older.then(|| OLDER_PAGE_MARKER.to_owned()),
            oldest_at: page
                .oldest_arrival_ms
                .and_then(DateTime::from_timestamp_millis),
        })
    }

    pub async fn message(&self, chat_id: &str, message_id: &str) -> Result<Message> {
        let native = ChatListing::new(self.session)
            .message(chat_id, message_id)
            .await?;
        graph_message(chat_id, &native).ok_or(Error::Unsupported(
            "a chat service message without a Graph shape",
        ))
    }

    async fn roster(
        &self,
        listing: &ChatListing,
        chat_id: String,
        version: String,
    ) -> Vec<NativeMember> {
        let chat_id = chat_id.as_str();
        if chat_id.is_empty() {
            return Vec::new();
        }
        if let Some(pair) = one_on_one_ids(chat_id) {
            return pair
                .into_iter()
                .map(|user_id| NativeMember {
                    user_id,
                    owner: false,
                    name: None,
                })
                .collect();
        }
        if let Some((known, members)) = ROSTERS.lock().unwrap().get(chat_id)
            && *known == version
        {
            return members.clone();
        }
        match listing.thread(chat_id).await {
            Ok(thread) => {
                remember_tenants(&thread);
                let members = thread_members(&thread);
                ROSTERS
                    .lock()
                    .unwrap()
                    .insert(chat_id.to_owned(), (version, members.clone()));
                members
            }
            Err(_) => ROSTERS
                .lock()
                .unwrap()
                .get(chat_id)
                .map(|(_, members)| members.clone())
                .unwrap_or_default(),
        }
    }

    async fn learn_profiles(&self, user_ids: &[String]) {
        let unknown: Vec<String> = {
            let known = PROFILES.lock().unwrap();
            let mut unknown: Vec<String> = user_ids
                .iter()
                .filter(|user_id| !known.contains_key(*user_id))
                .cloned()
                .collect();
            unknown.sort();
            unknown.dedup();
            unknown
        };
        if unknown.is_empty() {
            return;
        }
        let lookup = UserProfiles::new(self.session);
        let Ok(mut profiles) = lookup.fetch(&unknown).await else {
            return;
        };
        let missing: Vec<String> = unknown
            .iter()
            .filter(|user_id| !profiles.iter().any(|profile| &profile.user_id == *user_id))
            .cloned()
            .collect();
        if !missing.is_empty()
            && let Ok(federated) = lookup.fetch_federated(&missing).await
        {
            let mut external = EXTERNAL.lock().unwrap();
            for profile in &federated {
                external.insert(profile.user_id.clone(), profile.tenant_name.clone());
            }
            profiles.extend(federated);
        }
        let mut known = PROFILES.lock().unwrap();
        for user_id in unknown {
            known.insert(user_id, None);
        }
        for profile in profiles {
            known.insert(profile.user_id.clone(), Some(profile));
        }
    }

    /// `drop_unknown` leaves out ids the directory does not know, which in a 1:1 is a bot.
    fn named(&self, members: Vec<NativeMember>, drop_unknown: bool) -> Vec<Value> {
        let known = PROFILES.lock().unwrap();
        members
            .into_iter()
            .filter(|member| !drop_unknown || !matches!(known.get(&member.user_id), Some(None)))
            .map(|mut member| {
                let profile = known.get(&member.user_id).cloned().flatten();
                if member.name.as_deref().and_then(usable_name).is_none() {
                    member.name = profile
                        .as_ref()
                        .and_then(|profile| profile.display_name.clone())
                        .or(member.name.take());
                }
                graph_member(
                    &member,
                    profile
                        .as_ref()
                        .and_then(|profile| profile.email.as_deref()),
                )
            })
            .collect()
    }
}

const SENDER_NAME_PAGE: usize = 30;
/// What Teams Free answers for a person it cannot name.
const UNKNOWN_USER: &str = "Unknown User";
static PERSONAL_CONTACTS_LEARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn usable_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name != UNKNOWN_USER && !name.starts_with("live:")).then_some(name)
}

/// A roster member the directory gave no name.
fn unnamed(member: &NativeMember) -> bool {
    member.name.as_deref().and_then(usable_name).is_none()
        && profile_name(&member.user_id)
            .as_deref()
            .and_then(usable_name)
            .is_none()
}

/// Remembers `name` for `user_id` unless the directory already named them.
fn remember_name(known: &mut HashMap<String, Option<UserProfile>>, user_id: &str, name: &str) {
    let entry = known.entry(user_id.to_owned()).or_insert(None);
    let named = entry
        .as_ref()
        .and_then(|profile| profile.display_name.as_deref())
        .and_then(usable_name)
        .is_some();
    if named {
        return;
    }
    match entry {
        Some(profile) => profile.display_name = Some(name.to_owned()),
        None => {
            *entry = Some(UserProfile {
                user_id: user_id.to_owned(),
                display_name: Some(name.to_owned()),
                email: None,
                user_principal_name: None,
                job_title: None,
                department: None,
                tenant_name: None,
            })
        }
    }
}

/// Teams Free names contacts from two address books: its own (`contactsv2`) and the Skype one,
/// which still holds people the directory answers "Unknown User" for. Loaded once per run.
async fn learn_personal_contacts(session: &Session) {
    use std::sync::atomic::Ordering;
    if PERSONAL_CONTACTS_LEARNED.swap(true, Ordering::SeqCst) {
        return;
    }
    let names: Vec<(String, String)> = chatsvc::personal_contacts::personal_contact_names(session)
        .await
        .into_iter()
        .filter_map(|(mri, name)| usable_name(&name).map(|name| (mri, name.to_owned())))
        .collect();
    let mut known = PROFILES.lock().unwrap();
    for (mri, name) in names {
        if let Some(user_id) = session::mri_user_id(&mri) {
            remember_name(&mut known, user_id, &name);
        }
    }
}

/// Teams Free's directory does not know every contact (legacy Skype ids, people outside the
/// contact list), while each message carries its sender's display name. The newest messages of the
/// chat name its senders the way the Teams Free client does.
async fn learn_sender_names(listing: &ChatListing, chat_id: String) {
    let Ok(page) = listing.messages(&chat_id, None, SENDER_NAME_PAGE).await else {
        return;
    };
    let mut known = PROFILES.lock().unwrap();
    for message in &page.messages {
        let (Some(from), Some(name)) = (
            message["from"].as_str(),
            message["imdisplayname"].as_str().and_then(usable_name),
        ) else {
            continue;
        };
        let Some(user_id) = from.rsplit('/').next().and_then(session::mri_user_id) else {
            continue;
        };
        remember_name(&mut known, user_id, name);
    }
}

/// Directory people for profiles found outside the own organization, remembered as external.
pub fn remember_external(profiles: Vec<UserProfile>) -> Vec<graph::User> {
    let mut external = EXTERNAL.lock().unwrap();
    let mut known = PROFILES.lock().unwrap();
    profiles
        .into_iter()
        .map(|profile| {
            external.insert(profile.user_id.clone(), profile.tenant_name.clone());
            let user = graph::User {
                id: profile.user_id.clone(),
                display_name: profile.display_name.clone(),
                mail: profile.email.clone(),
                user_principal_name: profile.user_principal_name.clone(),
                job_title: profile.job_title.clone(),
                department: profile.department.clone(),
            };
            known.insert(profile.user_id.clone(), Some(profile));
            user
        })
        .collect()
}

pub fn user_has_address(
    mail: Option<&str>,
    user_principal_name: Option<&str>,
    query: &str,
) -> bool {
    let query = query.trim();
    [mail, user_principal_name]
        .into_iter()
        .flatten()
        .any(|address| address.eq_ignore_ascii_case(query))
}

pub fn is_email_address(query: &str) -> bool {
    let query = query.trim();
    query.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && domain.contains('.') && !query.contains(char::is_whitespace)
    })
}

fn remember_tenants(thread: &Value) {
    let mut tenants = TENANTS.lock().unwrap();
    for member in thread["members"].as_array().into_iter().flatten() {
        if let (Some(user_id), Some(tenant)) = (
            member["id"].as_str().and_then(session::mri_user_id),
            member["tenantId"]
                .as_str()
                .filter(|tenant| !tenant.is_empty()),
        ) {
            tenants.insert(user_id.to_owned(), tenant.to_owned());
        }
    }
}

/// People of other organizations the lookups met, with their organization's name when known.
/// A chat member whose tenant is not `home_tenant` counts too.
pub fn external_people(home_tenant: Option<&str>) -> Vec<(String, Option<String>)> {
    let mut people: HashMap<String, Option<String>> = EXTERNAL.lock().unwrap().clone();
    if let Some(home_tenant) = home_tenant {
        for (user_id, tenant) in TENANTS.lock().unwrap().iter() {
            if tenant != home_tenant {
                people.entry(user_id.clone()).or_default();
            }
        }
    }
    people.into_iter().collect()
}

/// What the directory lookups learned about a user, for callers outside the chat path.
pub fn known_profile(user_id: &str) -> Option<UserProfile> {
    PROFILES.lock().unwrap().get(user_id).cloned().flatten()
}

fn profile_name(user_id: &str) -> Option<String> {
    known_profile(user_id).and_then(|profile| profile.display_name)
}

fn profile_email(user_id: &str) -> Option<String> {
    known_profile(user_id).and_then(|profile| profile.email)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_chat_member_of_another_tenant_is_external() {
        super::remember_tenants(&serde_json::json!({"members": [
            {"id": "8:orgid:tenant-test-home", "tenantId": "home"},
            {"id": "8:orgid:tenant-test-guest", "tenantId": "other"},
        ]}));
        let people = super::external_people(Some("home"));
        assert!(
            people
                .iter()
                .any(|(user_id, _)| user_id == "tenant-test-guest")
        );
        assert!(
            !people
                .iter()
                .any(|(user_id, _)| user_id == "tenant-test-home")
        );
    }

    #[test]
    fn only_a_full_email_address_asks_for_people_of_other_organizations() {
        assert!(super::is_email_address(" ann@example.com "));
        assert!(!super::is_email_address("ann@example"));
        assert!(!super::is_email_address("ann example@x.com"));
        assert!(!super::is_email_address("@example.com"));
    }

    #[test]
    fn an_address_matches_mail_or_the_principal_name() {
        assert!(super::user_has_address(
            None,
            Some("Ada@Other.Example"),
            "ada@other.example"
        ));
        assert!(!super::user_has_address(
            Some("other@example.com"),
            Some("ada@other.example"),
            "missing@example.com"
        ));
    }
}
