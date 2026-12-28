//! Voicemail Pro console REST API: mailboxes, greetings, messages, operations
//! (play/delete/save/forward/reply) and MWI summaries.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use pbx_voicemail::{message_summary_body, Mailbox, Message, VoicemailError, VoicemailStore};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::ws::WsState;

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route(
            "/api/v1/voicemail/mailboxes",
            get(list_mailboxes).post(create_mailbox),
        )
        .route("/api/v1/voicemail/mailboxes/:mailbox", get(get_mailbox))
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/greeting",
            get(get_greeting).put(put_greeting).delete(delete_greeting),
        )
        .route("/api/v1/voicemail/mailboxes/:mailbox/mwi", get(get_mwi))
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages",
            get(list_messages),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id",
            get(get_message).delete(delete_message),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id/recording",
            get(get_recording),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id/play",
            post(play_message),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id/save",
            post(save_message),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id/forward",
            post(forward_message),
        )
        .route(
            "/api/v1/voicemail/mailboxes/:mailbox/messages/:id/reply",
            post(reply_message),
        )
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
}

pub(crate) fn permission(write: bool, path: &str) -> Option<&'static str> {
    if path.starts_with("/api/v1/voicemail") {
        Some(if write {
            "voicemail:write"
        } else {
            "voicemail:read"
        })
    } else {
        None
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMailbox {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GreetingPayload {
    wav_base64: String,
}

#[derive(Deserialize)]
struct ListMessagesQuery {
    #[serde(default)]
    include_deleted: bool,
}

#[derive(Deserialize)]
struct DeleteQuery {
    #[serde(default)]
    permanent: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForwardPayload {
    mailbox: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyPayload {
    #[serde(default)]
    mailbox: Option<String>,
    #[serde(default)]
    transcript: Option<String>,
    #[serde(default)]
    wav_base64: Option<String>,
}

fn store(state: &WsState) -> Result<Arc<VoicemailStore>, Response> {
    state.voicemail.clone().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Set voicemail.enabled = true to enable the voicemail API.",
        )
    })
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn failure(err: VoicemailError) -> Response {
    let status = match err {
        VoicemailError::NotFound(_) => StatusCode::NOT_FOUND,
        VoicemailError::InvalidMailbox(_)
        | VoicemailError::InvalidInput(_)
        | VoicemailError::Audio(_) => StatusCode::BAD_REQUEST,
        VoicemailError::Io(_)
        | VoicemailError::Storage(_)
        | VoicemailError::Provider(_)
        | VoicemailError::Stt(_)
        | VoicemailError::Smtp(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, &err.to_string())
}

fn parse_id(id: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(id).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid message id"))
}

fn decode_wav(encoded: &str) -> Result<Vec<u8>, Response> {
    BASE64
        .decode(encoded.trim())
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid base64 WAV payload"))
}

fn mailbox_view(
    store: &VoicemailStore,
    mailbox: &str,
) -> Result<serde_json::Value, VoicemailError> {
    let Some(entry) = store.mailbox(mailbox)? else {
        return Err(VoicemailError::NotFound(format!("mailbox {mailbox}")));
    };
    let mwi = store.mwi_summary(mailbox)?;
    Ok(json!({ "mailbox": entry, "mwi": mwi }))
}

fn message_view(
    store: &VoicemailStore,
    mailbox: &str,
    message: Message,
) -> Result<serde_json::Value, VoicemailError> {
    let mwi = store.mwi_summary(mailbox)?;
    Ok(json!({ "message": message, "mwi": mwi }))
}

async fn list_mailboxes(State(state): State<WsState>) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_mailboxes() {
        Ok(mailboxes) => Json(json!({ "mailboxes": mailboxes })).into_response(),
        Err(err) => failure(err),
    }
}

async fn create_mailbox(
    State(state): State<WsState>,
    Json(input): Json<CreateMailbox>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let mut mailbox = Mailbox::new(input.id, input.name);
    if let Some(email) = input.email {
        mailbox = mailbox.with_email(email);
    }
    match store.create_mailbox(mailbox) {
        Ok(created) => (StatusCode::CREATED, Json(created)).into_response(),
        Err(err) => failure(err),
    }
}

async fn get_mailbox(State(state): State<WsState>, Path(mailbox): Path<String>) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match mailbox_view(&store, &mailbox) {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn get_greeting(State(state): State<WsState>, Path(mailbox): Path<String>) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if let Err(err) = pbx_voicemail::store::validate_mailbox_id(&mailbox) {
        return failure(err);
    }
    match store.greeting_wav(&mailbox) {
        Ok(Some(wav)) => {
            (StatusCode::OK, [(header::CONTENT_TYPE, "audio/wav")], wav).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "greeting not set"),
        Err(err) => failure(err),
    }
}

async fn put_greeting(
    State(state): State<WsState>,
    Path(mailbox): Path<String>,
    Json(input): Json<GreetingPayload>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let wav = match decode_wav(&input.wav_base64) {
        Ok(wav) => wav,
        Err(response) => return response,
    };
    match store
        .set_greeting(&mailbox, Some(&wav))
        .and_then(|_| mailbox_view(&store, &mailbox))
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn delete_greeting(State(state): State<WsState>, Path(mailbox): Path<String>) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store
        .set_greeting(&mailbox, None)
        .and_then(|_| mailbox_view(&store, &mailbox))
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn get_mwi(State(state): State<WsState>, Path(mailbox): Path<String>) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.mailbox(&mailbox).and_then(|entry| match entry {
        Some(entry) => store.mwi_summary(&mailbox).map(|summary| (entry, summary)),
        None => Err(VoicemailError::NotFound(format!("mailbox {mailbox}"))),
    }) {
        Ok((_entry, summary)) => Json(json!({
            "mailbox": summary.mailbox,
            "new_messages": summary.new_messages,
            "saved_messages": summary.saved_messages,
            "waiting": summary.waiting,
            "body": message_summary_body(&summary),
        }))
        .into_response(),
        Err(err) => failure(err),
    }
}

async fn list_messages(
    State(state): State<WsState>,
    Path(mailbox): Path<String>,
    Query(query): Query<ListMessagesQuery>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.messages(&mailbox, query.include_deleted) {
        Ok(messages) => Json(json!({ "messages": messages })).into_response(),
        Err(err) => failure(err),
    }
}

async fn get_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store.message(&mailbox, id) {
        Ok(message) => Json(message).into_response(),
        Err(err) => failure(err),
    }
}

async fn get_recording(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store.recording(&mailbox, id) {
        Ok(wav) => (StatusCode::OK, [(header::CONTENT_TYPE, "audio/wav")], wav).into_response(),
        Err(err) => failure(err),
    }
}

async fn play_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store
        .play(&mailbox, id)
        .and_then(|(message, _wav)| message_view(&store, &mailbox, message))
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn delete_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
    Query(query): Query<DeleteQuery>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store
        .delete_message(&mailbox, id, query.permanent)
        .and_then(|message| message_view(&store, &mailbox, message))
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn save_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store
        .save_message(&mailbox, id)
        .and_then(|message| message_view(&store, &mailbox, message))
    {
        Ok(view) => Json(view).into_response(),
        Err(err) => failure(err),
    }
}

async fn forward_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
    Json(input): Json<ForwardPayload>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match store.forward(&mailbox, id, &input.mailbox) {
        Ok(message) => (StatusCode::CREATED, Json(message)).into_response(),
        Err(err) => failure(err),
    }
}

async fn reply_message(
    State(state): State<WsState>,
    Path((mailbox, id)): Path<(String, String)>,
    Json(input): Json<ReplyPayload>,
) -> Response {
    let store = match store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let id = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let wav = match input.wav_base64.as_deref() {
        Some(encoded) => match decode_wav(encoded) {
            Ok(wav) => Some(wav),
            Err(response) => return response,
        },
        None => None,
    };
    match store.reply(
        &mailbox,
        id,
        input.mailbox.as_deref(),
        wav.as_deref(),
        input.transcript.as_deref(),
    ) {
        Ok(message) => (StatusCode::CREATED, Json(message)).into_response(),
        Err(err) => failure(err),
    }
}
