//! Teams Free (personal account) address books, used to name people its directory cannot.

use serde_json::Value;
use session::{Method, Scope, Session};

const TEAMS_CONTACTS: &str = "https://teams.live.com/api/mt/beta/contactsv2";
const SKYPE_CONTACTS: &str = "https://contacts.skype.com/contacts/v2/users";
const GRAPH_ME: &str = "https://graph.microsoft.com/v1.0/me";

/// `(mri, display name)` from the Teams Free contacts and the older Skype contact list, which still
/// holds people the directory answers "Unknown User" for. Lists that fail to load are skipped.
pub async fn personal_contact_names(session: &Session) -> Vec<(String, String)> {
    let scope = Scope::graph("User.Read");
    let get = async |url: String| {
        session
            .request(Method::Get, &url, &scope, None)
            .await
            .map(|answer| answer.body)
            .ok()
    };
    let mut names = Vec::new();
    if let Some(body) = get(TEAMS_CONTACTS.to_owned()).await {
        names.extend(teams_contact_names(&body));
    }
    let me = get(GRAPH_ME.to_owned()).await;
    if let Some(me) = me.as_ref().and_then(|me| me["id"].as_str())
        && let Some(body) = get(format!("{SKYPE_CONTACTS}/{me}")).await
    {
        names.extend(skype_contact_names(&body));
    }
    names
}

fn teams_contact_names(body: &Value) -> Vec<(String, String)> {
    body["value"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|contact| {
            let mri = contact["mri"].as_str().or(contact["id"].as_str())?;
            Some((mri.to_owned(), contact["displayName"].as_str()?.to_owned()))
        })
        .collect()
}

fn skype_contact_names(body: &Value) -> Vec<(String, String)> {
    body["contacts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|contact| {
            Some((
                contact["mri"].as_str()?.to_owned(),
                contact["display_name"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_both_address_books() {
        let teams = json!({"value": [{"id": "8:live:ann", "displayName": "Ann"}]});
        assert_eq!(
            teams_contact_names(&teams),
            [("8:live:ann".to_owned(), "Ann".to_owned())]
        );
        let skype =
            json!({"contacts": [{"mri": "8:bob.old", "display_name": "Bob"}, {"mri": "8:x"}]});
        assert_eq!(
            skype_contact_names(&skype),
            [("8:bob.old".to_owned(), "Bob".to_owned())]
        );
    }
}
