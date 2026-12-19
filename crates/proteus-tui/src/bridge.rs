//! Project-scoped routes used by the native OpenCode store. Session paths
//! come exclusively from the owned Core process, never a client URI.
use crate::{
    catalog,
    conversation::Chat,
    events::{self, Output, now, stable},
    frontend,
    transport::Client,
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use percent_encoding::percent_decode_str;
use proteus_contracts::app_protocol::{
    AppSessionSummary, StdioRequest, commands::UserCommand, config::ConfigSummary,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, OnceCell, broadcast};

const VERSION: &str = "2.5.1";

pub fn query(raw: &str, name: &str) -> Option<String> {
    raw.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(k, v)| {
            if percent_decode_str(k).decode_utf8().ok()?.as_ref() != name {
                return None;
            }
            Some(
                percent_decode_str(&v.replace('+', " "))
                    .decode_utf8()
                    .ok()?
                    .into_owned(),
            )
        })
}

pub(crate) fn session_id(value: &str) -> bool {
    value.starts_with("ses_")
        && (5..=80).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// An upstream tab is created optimistically using the client's sessionID.
// Store just that opaque alias next to *UI* state. Reconstruct its mapping
// only for sessions returned by the scoped Core catalog on this launch.
struct Aliases(PathBuf);
impl Aliases {
    fn path(&self, dir: &Path) -> PathBuf {
        self.0.join(stable("session", &dir.to_string_lossy()))
    }
    fn resolve(&self, dir: &Path) -> String {
        std::fs::read_to_string(self.path(dir))
            .ok()
            .filter(|v| session_id(v))
            .unwrap_or_else(|| stable("ses", &dir.to_string_lossy()))
    }
    fn record(&self, dir: &Path, id: &str) -> Result<()> {
        use std::io::Write;
        ensure!(session_id(id), "Неверный идентификатор чата");
        let mut tmp = tempfile::NamedTempFile::new_in(&self.0)?;
        tmp.write_all(id.as_bytes())?;
        tmp.persist(self.path(dir))?;
        Ok(())
    }
}

struct Registry {
    unused: bool,
    chats: HashMap<String, Arc<Chat>>,
    paths: HashMap<PathBuf, String>,
}

pub struct Bridge {
    pub root: PathBuf,
    resume: Option<String>,
    pub events: broadcast::Sender<Bytes>,
    pub stream_id: String,
    project: String,
    api: Client,
    initial: PathBuf,
    config: Arc<ConfigSummary>,
    models: OnceCell<Vec<catalog::Model>>,
    aliases: Aliases,
    registry: Mutex<Registry>,
    children: crate::children::Children,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogScope {
    Current,
    Global,
}

impl CatalogScope {
    fn for_filters(
        root: &Path,
        root_project: &str,
        project: Option<&str>,
        directory: Option<&str>,
    ) -> Self {
        if project == Some(root_project) || directory.is_some_and(|d| Path::new(d) == root) {
            Self::Current
        } else {
            Self::Global
        }
    }
}

impl Bridge {
    pub async fn start(api: Client, resume: bool) -> Result<Arc<Self>> {
        let boot = api.bootstrap().await?;
        let initial = boot
            .session_dir
            .context("Для терминала нужно хранилище чатов Proteus")?;
        let config: ConfigSummary = api.scoped(&initial, "/config/local").await?;
        let root = boot.cwd.canonicalize()?;
        let project = stable("project", &root.to_string_lossy());
        let folder = frontend::workspace(&root)?.join("aliases");
        frontend::private_dir(&folder)?;
        let aliases = Aliases(folder);
        let instance = Arc::new(Self {
            root,
            project,
            config: Arc::new(config),
            models: OnceCell::new(),
            api,
            events: broadcast::channel(1024).0,
            stream_id: uuid::Uuid::new_v4().to_string(),
            resume: resume.then(|| aliases.resolve(&initial)),
            initial,
            aliases,
            children: Default::default(),
            registry: Mutex::new(Registry {
                unused: !resume,
                chats: HashMap::new(),
                paths: HashMap::new(),
            }),
        });
        if let Some(id) = &instance.resume {
            let sessions: Vec<AppSessionSummary> = instance
                .api
                .scoped(&instance.initial, "/sessions/current")
                .await
                .unwrap_or_default();
            let summary = sessions
                .iter()
                .find(|row| row.session_dir == instance.initial);
            let mut registry = instance.registry.lock().await;
            instance.register(
                &mut registry,
                id.clone(),
                instance.initial.clone(),
                &instance.root,
                summary,
                true,
            );
        }
        Ok(instance)
    }

    fn aliases_for(&self, workspace: &Path) -> Result<Aliases> {
        if workspace == self.root {
            return Ok(Aliases(self.aliases.0.clone()));
        }
        Ok(Aliases(
            frontend::workspace_slot(workspace)?.join("aliases"),
        ))
    }

    /// A terminal location is a selector over Core's own catalog. It must not
    /// provide an arbitrary directory for session creation or file access.
    async fn workspace(&self, directory: Option<&str>) -> Result<(PathBuf, Option<CatalogScope>)> {
        let Some(directory) = directory.filter(|s| !s.is_empty()) else {
            return Ok((self.root.clone(), None));
        };
        if Path::new(directory) == self.root {
            return Ok((self.root.clone(), None));
        }
        for refill in [false, true] {
            let refreshed = if refill {
                self.refresh(CatalogScope::Global).await?;
                Some(CatalogScope::Global)
            } else {
                None
            };
            if let Some(chat) = self
                .registry
                .lock()
                .await
                .chats
                .values()
                .find(|chat| chat.output.location["directory"] == directory)
            {
                return Ok((
                    PathBuf::from(chat.output.location["directory"].as_str().unwrap()),
                    refreshed,
                ));
            }
        }
        anyhow::bail!("Этот проект отсутствует в каталоге Proteus")
    }
    fn register(
        &self,
        registry: &mut Registry,
        id: String,
        dir: PathBuf,
        workspace: &Path,
        summary: Option<&AppSessionSummary>,
        opened: bool,
    ) -> Arc<Chat> {
        let output = Output {
            children: self.children.clone(),
            sequence: Default::default(),
            id: id.clone(),
            tx: self.events.clone(),
            location: json!({"directory":workspace}),
        };
        let chat = Arc::new(Chat::new(
            self.api.clone(),
            dir.clone(),
            output,
            &stable("project", &workspace.to_string_lossy()),
            &self.config,
            summary,
            opened,
        ));
        registry.paths.insert(dir, id.clone());
        registry.chats.insert(id, chat.clone());
        chat
    }

    async fn catalog(&self) -> Result<&[catalog::Model]> {
        Ok(self
            .models
            .get_or_try_init(|| async {
                let cfg = self
                    .api
                    .scoped::<ConfigSummary>(&self.initial, "/config")
                    .await
                    .unwrap_or_else(|_| (*self.config).clone());
                Ok::<_, anyhow::Error>(catalog::models(&cfg))
            })
            .await?
            .as_slice())
    }

    async fn refresh_for_request(
        &self,
        scope: CatalogScope,
        refreshed: Option<CatalogScope>,
    ) -> Result<()> {
        if refreshed != Some(scope) {
            self.refresh(scope).await?;
        }
        Ok(())
    }

    async fn refresh(&self, scope: CatalogScope) -> Result<()> {
        let all = scope == CatalogScope::Global;
        let rows: Vec<AppSessionSummary> = if all {
            self.api.get("/sessions").await?
        } else {
            self.api.scoped(&self.initial, "/sessions/current").await?
        };
        let mut registry = self.registry.lock().await;
        for row in &rows {
            if row.parent_session_id.is_some()
                || (!all && row.workspace_path != self.root)
                || registry.paths.contains_key(&row.session_dir)
                || (registry.unused && row.session_dir == self.initial)
            {
                continue;
            }
            let id = self
                .aliases_for(&row.workspace_path)?
                .resolve(&row.session_dir);
            if !registry.chats.contains_key(&id) {
                self.register(
                    &mut registry,
                    id,
                    row.session_dir.clone(),
                    &row.workspace_path,
                    Some(row),
                    false,
                );
            }
        }
        Ok(())
    }

    async fn find(&self, id: &str) -> Result<Option<Arc<Chat>>> {
        if !session_id(id) {
            return Ok(None);
        }
        if let Some(chat) = self.registry.lock().await.chats.get(id) {
            return Ok(Some(chat.clone()));
        }
        self.refresh(CatalogScope::Current).await?;
        if let Some(chat) = self.registry.lock().await.chats.get(id).cloned() {
            return Ok(Some(chat));
        }
        self.refresh(CatalogScope::Global).await?;
        Ok(self.registry.lock().await.chats.get(id).cloned())
    }

    pub async fn resolve_start(&self, start: crate::Start<'_>) -> Result<Option<String>> {
        use crate::Start;
        let selected = match start {
            Start::New => None,
            Start::Resumed => self.resume.clone(),
            Start::ById(id) => Some(id.to_owned()),
            Start::Latest => {
                let mut latest = None;
                for chat in self.catalog_chats(Some(&self.project), None, None).await? {
                    let updated = chat.updated().await;
                    // Match the stable descending /session sort, including ties.
                    if latest.as_ref().is_none_or(|(prior, _)| updated > *prior) {
                        latest = Some((updated, chat.output.id.clone()));
                    }
                }
                latest.map(|(_, id)| id)
            }
        };
        if let Some(id) = &selected {
            let chat = self
                .find(id)
                .await?
                .context("Чат не найден в этом профиле")?;
            chat.ready().await?;
        }
        Ok(selected)
    }

    async fn create(&self, input: Value) -> Result<Value> {
        ensure!(
            input["parentID"].is_null(),
            "Для дочернего чата выберите задачу Proteus"
        );
        let sid = input["id"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| events::id("ses"));
        ensure!(session_id(&sid), "Некорректный идентификатор чата");
        let (workspace, _) = self
            .workspace(input["location"]["directory"].as_str())
            .await?;
        let aliases = self.aliases_for(&workspace)?;
        frontend::private_dir(&aliases.0)?;
        let chat = {
            let mut registry = self.registry.lock().await;
            ensure!(!registry.chats.contains_key(&sid), "Чат уже существует");
            let dir = if registry.unused && workspace == self.root {
                registry.unused = false;
                self.initial.clone()
            } else {
                let opened = self.api.new_session(&self.initial, &workspace).await?;
                ensure!(
                    opened.workspace_path == workspace,
                    "Core открыл другую папку проекта"
                );
                opened.session_dir
            };
            aliases.record(&dir, &sid)?;
            self.register(&mut registry, sid, dir, &workspace, None, true)
        };
        chat.ready().await?;
        if input["model"].is_object() {
            chat.model(&input["model"]).await?
        }
        let info = chat.info().await;
        chat.output.emit("session.created",json!({"slug":chat.output.id,"version":VERSION,
            "projectID":chat.project,"location":chat.output.location,"subpath":"","agent":"proteus","model":info["model"]}));
        Ok(json!({"data":info}))
    }

    async fn catalog_chats<'a>(
        &self,
        project: Option<&'a str>,
        directory: Option<&'a str>,
        refreshed: Option<CatalogScope>,
    ) -> Result<impl Iterator<Item = Arc<Chat>> + 'a> {
        let scope = CatalogScope::for_filters(&self.root, &self.project, project, directory);
        self.refresh_for_request(scope, refreshed).await?;
        Ok(self.all().await.into_iter().filter(move |chat| {
            project.is_none_or(|id| chat.project == id)
                && directory.is_none_or(|dir| chat.output.location["directory"] == dir)
        }))
    }

    async fn sessions(&self, qs: &str, refreshed: Option<CatalogScope>) -> Result<Value> {
        // OpenCode represents a request for top-level sessions as
        // parentID=null. Only an actual parent selects a list of children.
        if has_parent(qs) {
            return Ok(json!({"data":[],"cursor":{"previous":null,"next":null}}));
        }
        let project = query(qs, "project");
        let directory = query(qs, "directory");
        let chats = self
            .catalog_chats(project.as_deref(), directory.as_deref(), refreshed)
            .await?;
        let mut list = vec![];
        let search = query(qs, "search").unwrap_or_default().to_lowercase();
        for chat in chats {
            let card = chat.session_card().await;
            if search.is_empty()
                || card
                    .title
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&search)
            {
                list.push(card);
            }
        }
        Ok(session_page(list, qs))
    }

    pub(crate) async fn archive_hints(&self) -> Vec<Bytes> {
        let watching: Vec<_> = self
            .registry
            .lock()
            .await
            .chats
            .values()
            .filter(|chat| chat.watching())
            .cloned()
            .collect();
        let mut hints = Vec::new();
        for chat in watching {
            if let Some(hint) = chat.archive_hint().await {
                hints.push(hint);
            }
        }
        hints
    }

    async fn all(&self) -> Vec<Arc<Chat>> {
        self.registry.lock().await.chats.values().cloned().collect()
    }

    pub async fn route(
        &self,
        method: &str,
        path: &str,
        qs: &str,
        input: Value,
        addr: SocketAddr,
    ) -> Result<Option<Value>> {
        let parts: Vec<_> = path.split('/').collect();
        let location_hint = query(qs, "location[directory]");
        // Only reuse the successful fill from validating this very request's
        // location, never an earlier admission or a different scope.
        let (workspace, refreshed) = self.workspace(location_hint.as_deref()).await?;
        // Move the rendered data into the envelope; json!(data) rebuilds the entire tree.
        let local = |data: Value| {
            let mut reply = json!({"location":{"directory":workspace}});
            reply["data"] = data;
            reply
        };
        let answer = match (method, parts.as_slice()) {
            ("GET", ["info"]) => {
                json!({"version":VERSION,"pid":std::process::id(),"hostname":"Proteus","urls":[format!("http://{addr}")],"paths":{"tmp":std::env::temp_dir()},"capabilities":{"persistentPty":false}})
            }
            ("GET", ["location"]) => {
                json!({"directory":workspace,"project":{"id":stable("project",&workspace.to_string_lossy()),"directory":workspace,"canonical":workspace}})
            }
            ("GET", ["project"]) => {
                self.refresh_for_request(CatalogScope::Global, refreshed)
                    .await?;
                // Borrow project IDs and paths until duplicate chats have
                // collapsed to a single project, preserving the last row.
                let chats = self.all().await;
                let root = json!(self.root);
                let mut projects =
                    std::collections::BTreeMap::from([(self.project.as_str(), &root)]);
                for chat in &chats {
                    projects.insert(chat.project.as_str(), &chat.output.location["directory"]);
                }
                Value::Array(projects.into_iter().map(|(id,path)|json!({"id":id,"canonical":path,"time":{"created":0,"updated":now(),"active":now()},"sandboxes":[]})).collect())
            }
            ("GET", ["config"]) => {
                let selected = catalog::selection(&self.config);
                if selected.is_null() {
                    json!([])
                } else {
                    json!([{"type":"document","path":workspace.join("Proteus"),"info":{"model":{"providerID":selected["providerID"],"model":selected["id"],"variant":selected["variant"]}}}])
                }
            }
            ("GET", ["model"]) => local(Value::Array(
                self.catalog()
                    .await?
                    .iter()
                    .map(catalog::Model::card)
                    .collect(),
            )),
            ("GET", ["model", "default"]) => {
                let rows = self.catalog().await?;
                local(
                    rows.iter()
                        .find(|row| row.current(&self.config))
                        .map(catalog::Model::card)
                        .unwrap_or_default(),
                )
            }
            ("GET", ["provider"]) => local(Value::Array(catalog::providers(self.catalog().await?))),
            ("GET", ["agent"]) => local(json!([catalog::agent(&self.config)])),
            ("GET", ["command"]) => {
                let commands: Vec<UserCommand> = serde_json::from_value(
                    self.api
                        .command(&self.initial, &StdioRequest::CommandCatalog { id: None })
                        .await?,
                )?;
                local(Value::Array(
                    commands
                        .into_iter()
                        .map(|c| {
                            let mut card =
                                json!({"name":c.name.trim_start_matches('/'),"description":null});
                            card["description"] = Value::String(c.description);
                            card
                        })
                        .collect(),
                ))
            }
            (
                "GET",
                ["fs", "list"]
                | ["integration" | "shell" | "mcp" | "plugin" | "skill" | "reference"],
            ) => local(json!([])),
            ("GET", ["mcp", "resource"]) => local(json!({"resources":[],"templates":[]})),
            ("GET", ["vcs"]) => local(json!({"branch":{}})),
            ("GET", ["experimental", "flag"]) => {
                local(json!({"full_codemode":false,"mcp_apps":false,"env_secrets":false}))
            }
            ("GET", ["experimental", "migration", "v1"]) => json!({"status":"completed"}),
            ("GET", ["experimental", "job"] | ["experimental", "session", _, "terminal"]) => {
                json!({"data":[]})
            }
            ("POST", ["rpc", "opencode.goal", "get"]) => json!({"output":null}),
            ("GET", ["session"]) => self.sessions(qs, refreshed).await?,
            ("GET", ["session", "active"]) => {
                let mut active = json!({});
                for chat in self.all().await {
                    if chat.running().await {
                        active[&chat.output.id] = json!({"type":"running"})
                    }
                }
                json!({"data":active})
            }
            ("GET", ["form"] | ["permission", "request"]) => {
                let mut rows = vec![];
                for chat in self.all().await {
                    rows.extend(chat.requests(parts[0]).await)
                }
                local(Value::Array(rows))
            }
            ("POST", ["session"]) => self.create(input).await?,
            ("GET", ["experimental", "session", sid, "export"]) => {
                let Some(chat) = self.find(sid).await? else {
                    return Ok(None);
                };
                chat.ready().await?;
                chat.export().await?
            }
            (_, ["session", sid, tail @ ..]) => {
                if let Some(child) = self.children.get(sid) {
                    return match (method, tail) {
                        ("GET", _) => {
                            child
                                .read(
                                    &self.api,
                                    &self.children,
                                    sid,
                                    tail,
                                    qs,
                                    catalog::selection(&self.config),
                                )
                                .await
                        }
                        ("POST", ["view"]) => Ok(Some(Value::Null)),
                        _ => anyhow::bail!("Чат субагента открыт только для чтения"),
                    };
                }
                let Some(chat) = self.find(sid).await? else {
                    return Ok(None);
                };
                chat.ready().await?;
                if tail.is_empty() && method == "GET" {
                    json!({"data":chat.info().await})
                } else {
                    return chat.route(method, tail, qs, input).await;
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(answer))
    }
}

fn has_parent(qs: &str) -> bool {
    query(qs, "parentID").is_some_and(|value| !value.is_empty() && value != "null")
}

fn session_page(mut list: Vec<crate::conversation::SessionCard>, qs: &str) -> Value {
    list.sort_by_key(|card| std::cmp::Reverse(card.updated));
    if query(qs, "order").as_deref() == Some("asc") {
        list.reverse();
    }
    let take = query(qs, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let skip = query(qs, "cursor")
        .and_then(|id| list.iter().position(|card| card.id == id))
        .map_or(0, |i| i + 1);
    let next = (list.len() - skip > take).then(|| &list[skip + take - 1].id);
    let mut page = json!({"data":null,"cursor":{"previous":null,"next":next}});
    page["data"] = Value::Array(
        list.drain(skip..)
            .take(take)
            .map(crate::conversation::SessionCard::render)
            .collect(),
    );
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn location_catalog_reuse_is_request_local_and_scope_exact() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::{Duration, timeout},
        };

        for (endpoint, filter, expected) in [
            ("project", "", vec!["/sessions"]),
            ("session", "&limit=1", vec!["/sessions"]),
            ("session", "&directory=/fixture-foreign", vec!["/sessions"]),
            (
                "session",
                "&project=fixture-root",
                vec!["/sessions", "/sessions/current?"],
            ),
            (
                "session",
                "&directory=/fixture-root",
                vec!["/sessions", "/sessions/current?"],
            ),
        ] {
            let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = server.local_addr().unwrap();
            let api = Client::new(address, "test".into());
            let aliases = tempfile::tempdir().unwrap();
            let bridge = Bridge {
                root: "/fixture-root".into(),
                resume: None,
                events: broadcast::channel(4).0,
                stream_id: "fixture".into(),
                project: "fixture-root".into(),
                api,
                initial: "/fixture-unlisted".into(),
                config: Arc::new(ConfigSummary::default()),
                models: OnceCell::new(),
                aliases: Aliases(aliases.path().into()),
                registry: Mutex::new(Registry {
                    unused: false,
                    chats: HashMap::new(),
                    paths: HashMap::new(),
                }),
                children: Default::default(),
            };
            let foreign = AppSessionSummary::new(
                "/fixture-chat".into(),
                uuid::Uuid::new_v4(),
                "/fixture-foreign".into(),
                1,
                Some(42),
                Some("foreign chat".into()),
            );
            let task = tokio::spawn(async move {
                // The later, distinct project request must still perform its own
                // global scan, even though this workspace is now in the registry.
                for path in expected.into_iter().chain(["/sessions", "/sessions"]) {
                    let (tcp, _) = server.accept().await.unwrap();
                    let mut socket = BufReader::new(tcp);
                    let mut first = String::new();
                    socket.read_line(&mut first).await.unwrap();
                    let url = first.split_whitespace().nth(1).unwrap();
                    let matches = if path.ends_with('?') {
                        url.starts_with(path)
                    } else {
                        url == path
                    };
                    assert!(matches, "expected {path}, got {first}");
                    loop {
                        let mut line = String::new();
                        if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let reply = if path.ends_with('?') {
                        json!([])
                    } else {
                        json!([&foreign])
                    };
                    let reply = reply.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                        reply.len()
                    );
                    socket
                        .get_mut()
                        .write_all(response.as_bytes())
                        .await
                        .unwrap();
                }
            });
            timeout(Duration::from_secs(5), async {
                let first = bridge
                    .route(
                        "GET",
                        endpoint,
                        &format!("location[directory]=/fixture-foreign{filter}"),
                        Value::Null,
                        address,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                if endpoint == "project" {
                    assert_eq!(first.as_array().unwrap().len(), 2);
                } else {
                    let size = if filter.ends_with("fixture-root") {
                        0
                    } else {
                        1
                    };
                    assert_eq!(first["data"].as_array().unwrap().len(), size);
                }
                let projects = bridge
                    .route(
                        "GET",
                        "project",
                        "location[directory]=/fixture-foreign",
                        Value::Null,
                        address,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(projects.as_array().unwrap().len(), 2);
                let denied = bridge
                    .route(
                        "GET",
                        "session",
                        "location[directory]=/not-in-catalog",
                        Value::Null,
                        address,
                    )
                    .await;
                assert!(denied.is_err());
                task.await.unwrap();
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn late_subscriber_receives_the_same_archive_hint_without_a_new_core_read() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use proteus_contracts::app_protocol::{
            AppServerEvent, AppSessionSnapshot, AppTranscriptCursor, StdioOutput,
        };
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::{TcpListener, TcpStream},
            sync::oneshot,
            time::{Duration, timeout},
        };

        timeout(Duration::from_secs(5), async {
            let core = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = core.local_addr().unwrap();
            let aliases = tempfile::tempdir().unwrap();
            let bridge = Arc::new(Bridge {
                root: "/fixture-root".into(),
                resume: None,
                events: broadcast::channel(4).0,
                stream_id: "fixture".into(),
                project: "fixture-root".into(),
                api: Client::new(address, "test".into()),
                initial: "/fixture-chat".into(),
                config: Arc::new(ConfigSummary::default()),
                models: OnceCell::new(),
                aliases: Aliases(aliases.path().into()),
                registry: Mutex::new(Registry {
                    unused: false,
                    chats: HashMap::new(),
                    paths: HashMap::new(),
                }),
                children: Default::default(),
            });
            let chat = {
                let mut registry = bridge.registry.lock().await;
                bridge.register(&mut registry,"ses_fixture".into(),bridge.initial.clone(),&bridge.root,None,true);
                registry.chats.get("ses_fixture").unwrap().clone()
            };
            let (go, gate) = oneshot::channel();
            let publish = |seq, history| format!("data: {}\n\n", serde_json::to_string(&StdioOutput::Event {
                event: Box::new(AppServerEvent::SessionSnapshot { snapshot:Box::new(AppSessionSnapshot {
                    session_id: "00000000-0000-0000-0000-000000000102".parse().unwrap(),
                    stream_id: "one-watch".into(),
                    seq, root_thread_id:None, transcript:vec![], history, execution:Default::default(),
                })}),
            }).unwrap());
            let send = tokio::spawn(async move {
                for (endpoint, config) in [("/config/local", true), ("/events", false)] {
                    let (tcp, _) = core.accept().await.unwrap();
                    let mut reader = BufReader::new(tcp);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    assert!(line.split_whitespace().nth(1).unwrap().starts_with(endpoint), "{line}");
                    loop {
                        line.clear();
                        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" { break; }
                    }
                    let mut tcp = reader.into_inner();
                    if config {
                        let body = serde_json::to_string(&ConfigSummary::default()).unwrap();
                        tcp.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                    } else {
                        tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
                        tcp.write_all(publish(1, None).as_bytes()).await.unwrap();
                        gate.await.unwrap();
                        tcp.write_all(publish(2, Some(AppTranscriptCursor {
                            revision:"confirmed".into(),before:25,base:None,
                        })).as_bytes()).await.unwrap();
                        let shutdown = serde_json::to_string(&StdioOutput::Event{event:Box::new(AppServerEvent::Shutdown)}).unwrap();
                        tcp.write_all(format!("data: {shutdown}\n\n").as_bytes()).await.unwrap();
                        break;
                    }
                }
            });
            chat.ready().await.unwrap();
            assert!(bridge.archive_hints().await.is_empty());
            go.send(()).unwrap();
            let retained = loop {
                if let Some(frame) = bridge.archive_hints().await.pop() { break frame; }
                tokio::task::yield_now().await;
            };
            assert_eq!(bridge.events.receiver_count(),0);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let here = listener.local_addr().unwrap();
            let adapter = tokio::spawn(crate::api::serve(listener,bridge.clone(),"test".into()));
            let mut client = TcpStream::connect(here).await.unwrap();
            let basic = STANDARD.encode("opencode:test");
            client.write_all(format!("GET /api/event HTTP/1.1\r\nHost: {here}\r\nAuthorization: Basic {basic}\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = Vec::new();
            let mut block = [0u8;4096];
            while !response.windows(retained.len()).any(|bytes| bytes==retained.as_ref()) {
                let n = client.read(&mut block).await.unwrap();
                assert!(n > 0 && response.len() < 16384);
                response.extend_from_slice(&block[..n]);
            }
            assert!(String::from_utf8_lossy(&response).contains("\"server.connected\""));
            adapter.abort();
            send.await.unwrap();
        }).await.unwrap();
    }

    #[test]
    fn root_sessions_are_distinct_from_children() {
        for query in [
            "",
            "parentID=",
            "order=desc&parentID=null&limit=20",
            "parentID=%6Eull",
        ] {
            assert!(!has_parent(query));
        }
        assert!(has_parent("parentID=ses_1234&limit=3"));
    }

    #[test]
    fn resume_accepts_only_opaque_session_ids() {
        for bad in [
            "",
            "ses_",
            "ses_../x",
            "-a",
            "foo",
            "ses_%2f",
            &"ses_".repeat(21),
        ] {
            assert!(crate::Start::session(bad).is_err());
        }
        assert!(crate::Start::session("ses_1234abCD").is_ok());
    }
}
