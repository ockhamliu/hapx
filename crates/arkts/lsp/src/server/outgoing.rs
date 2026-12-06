//! URI projection at the protocol boundary, without another queue or worker.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lsp_server::{Message, RequestId};
use serde_json::Value;

use crate::text::{path_to_uri, uri_to_path};

use super::outcomes::OutcomeMeter;

const MAX_REQUEST_PROJECTIONS: usize = 4096;

#[derive(Clone, Default)]
struct Projection {
    exact: HashMap<String, String>,
    prefixes: Vec<(PathBuf, PathBuf)>,
    /// The request method, so a terminal response can be attributed without a
    /// second request table.
    method: Option<String>,
    /// `interactive`/`background`, set by the handler table before the answer
    /// is produced.
    class: Option<String>,
}

impl Projection {
    fn uri(&self, uri: &str, open: &HashMap<String, String>) -> String {
        if let Some(original) = self.exact.get(uri) {
            return original.clone();
        }
        if let Some(original) = open.get(uri) {
            return original.clone();
        }
        let Some(path) = uri_to_path(uri) else {
            return uri.to_owned();
        };
        self.prefixes
            .iter()
            .find_map(|(internal, external)| {
                path.strip_prefix(internal)
                    .ok()
                    .map(|relative| path_to_uri(&external.join(relative)))
            })
            .unwrap_or_else(|| uri.to_owned())
    }
}

#[derive(Default)]
struct Tables {
    requests: HashMap<RequestId, Projection>,
    open: HashMap<String, String>,
    incoming: HashMap<String, String>,
}

#[derive(Clone)]
pub(super) struct Sender {
    raw: crossbeam_channel::Sender<Message>,
    tables: Arc<Mutex<Tables>>,
    outcomes: Arc<Mutex<Option<Arc<OutcomeMeter>>>>,
}

impl From<crossbeam_channel::Sender<Message>> for Sender {
    fn from(raw: crossbeam_channel::Sender<Message>) -> Self {
        Self {
            raw,
            tables: Arc::default(),
            outcomes: Arc::default(),
        }
    }
}

impl Sender {
    pub(super) fn raw(&self) -> &crossbeam_channel::Sender<Message> {
        &self.raw
    }

    /// Attach the session's production terminal meter.
    ///
    /// Idempotent: the last attachment wins, and a session that never attaches
    /// records nothing (in-memory tests, embedders that do not expose stats).
    pub(super) fn attach_outcomes(&self, outcomes: Arc<OutcomeMeter>) {
        *self
            .outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcomes);
    }

    /// Note the queue class of one in-flight request.
    ///
    /// The handler table is the only place that knows whether a request is
    /// interactive or background; recording it here keeps the terminal counter
    /// in one place instead of a second capability table.
    pub(super) fn note_class(&self, id: &RequestId, class: &'static str) {
        let mut tables = self.tables.lock().expect("URI projections");
        if let Some(projection) = tables.requests.get_mut(id) {
            projection.class = Some(class.to_owned());
        }
    }

    fn outcomes(&self) -> Option<Arc<OutcomeMeter>> {
        self.outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn send(
        &self,
        mut message: Message,
    ) -> Result<(), crossbeam_channel::SendError<Message>> {
        {
            let mut tables = self.tables.lock().expect("URI projections");
            let projection = match &message {
                Message::Response(response) => {
                    let projection = tables.requests.remove(&response.id).unwrap_or_default();
                    if let Some(meter) = self.outcomes() {
                        meter.finish(
                            response,
                            projection.method.as_deref(),
                            projection.class.as_deref(),
                        );
                    }
                    projection
                }
                _ => Projection::default(),
            };
            match &mut message {
                Message::Response(response) => match &mut response.response_result {
                    Ok(result) => rewrite(result, &mut |uri| projection.uri(uri, &tables.open)),
                    Err(error) => {
                        if let Some(data) = &mut error.data {
                            rewrite(data, &mut |uri| projection.uri(uri, &tables.open));
                        }
                    }
                },
                Message::Notification(notification) => {
                    rewrite(&mut notification.params, &mut |uri| {
                        projection.uri(uri, &tables.open)
                    })
                }
                Message::Request(request) => rewrite(&mut request.params, &mut |uri| {
                    projection.uri(uri, &tables.open)
                }),
            }
        }
        self.raw.send(message)
    }

    pub(super) fn client_uri(&self, internal: &str) -> String {
        self.tables
            .lock()
            .expect("URI projections")
            .open
            .get(internal)
            .cloned()
            .unwrap_or_else(|| internal.to_owned())
    }

    pub(super) fn normalize(
        &self,
        message: &mut Message,
        roots: &[(PathBuf, PathBuf)],
    ) -> Result<(), &'static str> {
        let (params, id, method) = match message {
            Message::Request(request) => (
                &mut request.params,
                Some(request.id.clone()),
                request.method.as_str(),
            ),
            Message::Notification(notification) => {
                (&mut notification.params, None, notification.method.as_str())
            }
            Message::Response(_) => return Ok(()),
        };
        let mut tables = self.tables.lock().expect("URI projections");
        if id
            .as_ref()
            .is_some_and(|id| !tables.requests.contains_key(id))
            && tables.requests.len() >= MAX_REQUEST_PROJECTIONS
        {
            return Err(
                "too many pending URI projections; retry after outstanding requests settle",
            );
        }
        let mut projection = Projection::default();
        if let Some(id) = &id
            && let Some(meter) = self.outcomes()
        {
            meter.start(id, method);
        }
        projection.method = Some(method.to_owned());
        let opening = method == "textDocument/didOpen";
        let closing = method == "textDocument/didClose";
        let mut refused_alias = false;
        rewrite(params, &mut |external| {
            let path = uri_to_path(external);
            let actual = path
                .as_ref()
                .map(|path| crate::project::scope::canonical_identity(path));
            let owner = actual.as_ref().and_then(|actual| {
                roots
                    .iter()
                    .filter(|(_, physical)| actual.starts_with(physical))
                    .max_by_key(|(_, physical)| physical.components().count())
            });
            let target = owner.and_then(|(logical, physical)| {
                actual
                    .as_ref()
                    .and_then(|actual| actual.strip_prefix(physical).ok())
                    .map(|relative| logical.join(relative))
            });
            if let Some(internal) = tables.incoming.get(external).cloned()
                && target
                    .as_ref()
                    .is_some_and(|target| uri_to_path(&internal).as_ref() != Some(target))
            {
                tables.incoming.remove(external);
                tables.open.remove(&internal);
            }
            if let Some(internal) = tables.incoming.get(external).cloned() {
                projection
                    .exact
                    .insert(internal.clone(), external.to_owned());
                if let (Some(internal_path), Some(mut external_root)) =
                    (uri_to_path(&internal), uri_to_path(external))
                    && let Some((logical, _)) = roots
                        .iter()
                        .find(|(logical, _)| internal_path.starts_with(logical))
                    && let Ok(relative) = internal_path.strip_prefix(logical)
                {
                    for _ in relative.components() {
                        external_root.pop();
                    }
                    projection.prefixes.push((logical.clone(), external_root));
                }
                if closing {
                    tables.open.remove(&internal);
                    tables.incoming.remove(external);
                }
                return internal;
            }
            let Some(path) = path else {
                return external.to_owned();
            };
            // Only the selected project's physical tree is projected. SDK and
            // dependency locations outside it keep their own valid URIs.
            let Some((logical_root, physical_root)) = owner else {
                return external.to_owned();
            };
            let Some(actual) = actual else {
                return external.to_owned();
            };
            let Ok(relative) = actual.strip_prefix(physical_root) else {
                return external.to_owned();
            };
            let logical = logical_root.join(relative);
            let mut internal = path_to_uri(&logical);
            if opening
                && tables
                    .open
                    .get(&internal)
                    .is_some_and(|original| original != external)
            {
                let Some(encoded) = distinct_encoding(&internal, &tables.open) else {
                    refused_alias = true;
                    return external.to_owned();
                };
                internal = encoded;
            }
            projection
                .exact
                .insert(internal.clone(), external.to_owned());
            // Freeze the client's prefix for closed-file Locations and edits.
            let mut external_root = path.clone();
            for _ in relative.components() {
                external_root.pop();
            }
            projection
                .prefixes
                .push((logical_root.to_path_buf(), external_root));
            if opening {
                tables.open.insert(internal.clone(), external.to_owned());
                tables
                    .incoming
                    .insert(external.to_owned(), internal.clone());
            }
            internal
        });
        if refused_alias {
            return Err(
                "too many simultaneously open URI aliases for one file; close an alias and retry",
            );
        }
        projection
            .prefixes
            .retain(|(internal, external)| internal != external);
        projection.exact.retain(|internal, external| {
            internal != external
                || tables
                    .open
                    .get(internal)
                    .is_some_and(|open| open != external)
        });
        if let Some(id) = id
            && (!projection.exact.is_empty()
                || !projection.prefixes.is_empty()
                || projection.method.is_some())
        {
            tables.requests.insert(id, projection);
        }
        Ok(())
    }
}

fn distinct_encoding(uri: &str, occupied: &HashMap<String, String>) -> Option<String> {
    // Percent encodings are standard aliases of the same file URI. Keeping a
    // distinct VFS key preserves two simultaneously open buffers and versions.
    let positions: Vec<_> = uri
        .bytes()
        .enumerate()
        .skip("file://".len())
        .filter(|(_, byte)| byte.is_ascii_alphanumeric())
        .take(63)
        .collect();
    for mask in 1u64..=4096 {
        let mut candidate = uri.to_owned();
        for (bit, &(offset, byte)) in positions.iter().enumerate().rev() {
            if mask & (1u64 << bit) != 0 {
                candidate.replace_range(offset..offset + 1, &format!("%{byte:02X}"));
            }
        }
        if !occupied.contains_key(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn uri_field(key: &str) -> bool {
    matches!(key, "uri" | "targetUri" | "oldUri" | "newUri" | "rootUri")
}

fn rewrite(value: &mut Value, map: &mut impl FnMut(&str) -> String) {
    match value {
        Value::Array(values) => {
            for value in values {
                rewrite(value, map);
            }
        }
        Value::Object(object) => {
            let mut rewritten = serde_json::Map::new();
            for (key, mut value) in std::mem::take(object) {
                if uri_field(&key) {
                    if let Value::String(uri) = &mut value {
                        *uri = map(uri);
                    }
                } else {
                    rewrite(&mut value, map);
                }
                if key == "changes"
                    && let Value::Object(changes) = &mut value
                {
                    *changes = std::mem::take(changes)
                        .into_iter()
                        .map(|(uri, edits)| (map(&uri), edits))
                        .collect();
                }
                rewritten.insert(key, value);
            }
            *object = rewritten;
        }
        _ => {}
    }
}

pub(super) struct Connection {
    inner: Option<lsp_server::Connection>,
    pub(super) sender: Sender,
}

impl From<lsp_server::Connection> for Connection {
    fn from(inner: lsp_server::Connection) -> Self {
        let sender = inner.sender.clone().into();
        Self {
            inner: Some(inner),
            sender,
        }
    }
}

impl std::ops::Deref for Connection {
    type Target = lsp_server::Connection;
    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().expect("live connection")
    }
}

impl Connection {
    #[cfg(test)]
    pub(super) fn memory() -> (Self, Self) {
        let (server, client) = lsp_server::Connection::memory();
        (server.into(), client.into())
    }
    #[cfg(test)]
    pub(super) fn into_raw(mut self) -> lsp_server::Connection {
        self.inner.take().expect("live connection")
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut tables = self.sender.tables.lock().expect("URI projections");
        tables.requests.clear();
        tables.open.clear();
        tables.incoming.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_server::{Notification, Request, Response};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn uri_fields_and_edit_keys_are_projected_but_documentation_and_external_locations_are_not() {
        let (raw, receiver) = crossbeam_channel::unbounded();
        let sender = Sender::from(raw);
        #[cfg(unix)]
        let (logical, actual) = ("/logical/project", "/actual/project");
        #[cfg(windows)]
        let (logical, actual) = (r"C:\logical\project", r"C:\actual\project");
        let roots = [(PathBuf::from(logical), PathBuf::from(actual))];
        let external = crate::text::path_to_uri(&Path::new(actual).join("main.ets"));
        let mut message = Message::Request(Request::new(
            1.into(),
            "textDocument/definition".into(),
            json!({"textDocument":{"uri":external}}),
        ));
        sender.normalize(&mut message, &roots).expect("normalize");
        let internal = crate::text::path_to_uri(&Path::new(logical).join("main.ets"));
        sender
            .send(Message::Response(Response::new_ok(
                1.into(),
                json!({
                    "uri":internal.clone(), "documentation":internal.clone(),
                    "changes":{(internal.clone()):[{"newText":internal.clone()}]},
                    "location":{"uri":"file:///vendor/sdk/api.d.ts"},
                    "data":{"uri":internal.clone()},
                }),
            )))
            .expect("send");
        let Message::Response(response) = receiver.recv().expect("response") else {
            panic!("response");
        };
        let value = response.response_result.expect("result");
        assert_eq!(value["uri"], external);
        assert_eq!(value["documentation"], internal);
        assert_eq!(value["changes"][&external][0]["newText"], internal);
        assert_eq!(value["data"]["uri"], external);
        assert_eq!(value["location"]["uri"], "file:///vendor/sdk/api.d.ts");
        assert!(sender.tables.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn simultaneous_standard_uri_aliases_keep_distinct_internal_document_keys_and_versions() {
        let (raw, _receiver) = crossbeam_channel::unbounded();
        let sender = Sender::from(raw);
        #[cfg(unix)]
        let (logical, actual) = ("/logical", "/actual");
        #[cfg(windows)]
        let (logical, actual) = (r"C:\logical", r"C:\actual");
        let roots = [(PathBuf::from(logical), PathBuf::from(actual))];
        let first_uri = crate::text::path_to_uri(&Path::new(actual).join("main.ets"));
        let mut first = Message::Notification(Notification::new(
            "textDocument/didOpen".into(),
            json!({"textDocument":{"uri":first_uri,"version":7}}),
        ));
        let mut second = Message::Notification(Notification::new(
            "textDocument/didOpen".into(),
            json!({"textDocument":{"uri":first_uri.replace("main.ets","%6Dain.ets"),"version":19}}),
        ));
        sender.normalize(&mut first, &roots).unwrap();
        sender.normalize(&mut second, &roots).unwrap();
        let Message::Notification(first) = first else {
            panic!("notification");
        };
        let Message::Notification(second) = second else {
            panic!("notification");
        };
        assert_ne!(
            first.params["textDocument"]["uri"],
            second.params["textDocument"]["uri"]
        );
        assert_eq!(
            uri_to_path(first.params["textDocument"]["uri"].as_str().unwrap()),
            uri_to_path(second.params["textDocument"]["uri"].as_str().unwrap())
        );
        assert_eq!(first.params["textDocument"]["version"], 7);
        assert_eq!(second.params["textDocument"]["version"], 19);
    }

    #[test]
    fn error_send_failure_and_connection_drop_release_request_projections() {
        let (raw, receiver) = crossbeam_channel::unbounded();
        let sender = Sender::from(raw);
        #[cfg(unix)]
        let (logical, actual) = ("/logical", "/actual");
        #[cfg(windows)]
        let (logical, actual) = (r"C:\logical", r"C:\actual");
        let roots = [(PathBuf::from(logical), PathBuf::from(actual))];
        let mut request = Message::Request(Request::new(
            1.into(),
            "textDocument/hover".into(),
            json!({"textDocument":{"uri":crate::text::path_to_uri(&Path::new(actual).join("main.ets"))}}),
        ));
        sender.normalize(&mut request, &roots).unwrap();
        drop(receiver);
        let response = Response::new_err(1.into(), -32800, "cancelled".into());
        assert!(sender.send(Message::Response(response)).is_err());
        assert!(sender.tables.lock().unwrap().requests.is_empty());
        let (connection, _client) = Connection::memory();
        connection.sender.normalize(&mut request, &roots).unwrap();
        let held_sender = connection.sender.clone();
        drop(connection);
        assert!(held_sender.tables.lock().unwrap().requests.is_empty());
    }
}
