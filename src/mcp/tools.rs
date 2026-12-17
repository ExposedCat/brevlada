use super::{Server, actions, compose, protocol::DispatchError, read};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) fn dispatch(
    server: &mut Server,
    name: &str,
    arguments: Value,
) -> std::result::Result<Value, DispatchError> {
    match name {
        "list_accounts" => run_no_args(|| read::list_accounts(server)),
        "list_folders" => run(arguments, |args| read::list_folders(server, args)),
        "sync_folder" => run(arguments, |args| read::sync_folder(server, args)),
        "list_messages" => run(arguments, |args| read::list_messages(server, args)),
        "search_messages" => run(arguments, |args| read::search_messages(server, args)),
        "read_message" => run(arguments, |args| read::read_message(server, args)),
        "read_thread" => run(arguments, |args| read::read_thread(server, args)),
        "get_attachment" => run(arguments, |args| read::get_attachment(server, args)),
        "send_email" => run(arguments, |args| compose::send_email(server, args)),
        "reply_email" => run(arguments, |args| compose::reply_email(server, args)),
        "forward_email" => run(arguments, |args| compose::forward_email(server, args)),
        "save_draft" => run(arguments, |args| compose::save_draft(server, args)),
        "send_draft" => run(arguments, |args| compose::send_draft(server, args)),
        "delete_draft" => run(arguments, |args| compose::delete_draft(server, args)),
        "archive_messages" => run(arguments, |args| actions::archive_messages(server, args)),
        "delete_messages" => run(arguments, |args| actions::delete_messages(server, args)),
        "move_messages" => run(arguments, |args| actions::move_messages(server, args)),
        "copy_messages" => run(arguments, |args| actions::copy_messages(server, args)),
        "mark_messages" => run(arguments, |args| actions::mark_messages(server, args)),
        "manage_folder" => run(arguments, |args| actions::manage_folder(server, args)),
        "reply_calendar_invite" => run(arguments, |args| {
            compose::reply_calendar_invite(server, args)
        }),
        "unsubscribe" => run(arguments, |args| actions::unsubscribe(server, args)),
        other => Err(DispatchError::InvalidParams(format!(
            "Unknown tool: {other}"
        ))),
    }
}

fn run<T: DeserializeOwned>(
    arguments: Value,
    handler: impl FnOnce(T) -> anyhow::Result<Value>,
) -> std::result::Result<Value, DispatchError> {
    let parsed: T = serde_json::from_value(arguments)
        .map_err(|error| DispatchError::InvalidParams(format!("Invalid arguments: {error}")))?;
    handler(parsed).map_err(|error| DispatchError::ToolFailed(format!("{error:#}")))
}

fn run_no_args(
    handler: impl FnOnce() -> anyhow::Result<Value>,
) -> std::result::Result<Value, DispatchError> {
    handler().map_err(|error| DispatchError::ToolFailed(format!("{error:#}")))
}
