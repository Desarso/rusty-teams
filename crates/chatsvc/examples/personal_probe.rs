//! Teams Free smoke test against a running app's browser: lists chats and, with `--send <conversation>`,
//! posts one message there (use `48:notes`, the own notes chat).
//!
//! With `--clean <conversation>` it deletes the test messages this probe posted there.
//!
//! `cargo run -p chatsvc --example personal_probe -- [--send 48:notes] [--clean 48:notes]`

use chatsvc::{ChatListing, ConversationRef, Messages};
use serde_json::json;
use session::{DEFAULT_ENDPOINT, Session, SessionConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    session::set_personal_account(true);
    let session = Session::connect_with(DEFAULT_ENDPOINT, SessionConfig::for_app()).await?;
    let page = ChatListing::new(&session)
        .page(&ChatListing::new(&session).first_page_url(10))
        .await?;
    println!("chats on the first page: {}", page.conversations.len());
    let arguments: Vec<String> = std::env::args().collect();
    if let Some(at) = arguments.iter().position(|argument| argument == "--send") {
        let conversation = arguments
            .get(at + 1)
            .ok_or("--send needs a conversation id")?;
        let id = Messages::new(&session)
            .post_message(
                &ConversationRef::chat(conversation),
                "<p>Rusty Teams personal account test</p>",
                "",
                &json!({}),
            )
            .await?;
        println!("sent message {id}");
        let newest = ChatListing::new(&session)
            .messages(conversation, None, 1)
            .await?;
        println!("newest message id: {}", newest.messages[0]["id"]);
    }
    if let Some(at) = arguments.iter().position(|argument| argument == "--clean") {
        let conversation = arguments
            .get(at + 1)
            .ok_or("--clean needs a conversation id")?;
        let page = ChatListing::new(&session)
            .messages(conversation, None, 50)
            .await?;
        let messages = Messages::new(&session);
        for message in &page.messages {
            let content = message["content"].as_str().unwrap_or_default();
            let deleted = message["properties"]["deletetime"].is_string();
            if content.contains("Rusty Teams personal account test") && !deleted {
                let id = message["id"].as_str().unwrap_or_default();
                messages
                    .soft_delete_message(&ConversationRef::chat(conversation), id)
                    .await?;
                println!("deleted test message {id}");
            }
        }
    }
    Ok(())
}
