//! MCP servers as the group's configuration names them, and what a provider gets.
use jsrt::{Map, Value, json};
use std::path::{Component, Path, PathBuf};

pub type McpServers = Vec<(String, McpServer)>;

#[derive(Clone, Debug, PartialEq)]
pub enum McpServer {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Map<String, Value>,
        /// The folder, inside the container, of the plugin this server came with.
        plugin_root: Option<String>,
        cwd: Option<String>,
        /// Fields this version does not know, passed on as they are.
        rest: Map<String, Value>,
    },
    Http(Value),
}

impl McpServer {
    pub fn from_value(value: &Value) -> Self {
        if value["type"] == "http" {
            return Self::Http(value.clone());
        }
        let mut rest = value.as_object().cloned().unwrap_or_default();
        let mut take = |key: &str| rest.shift_remove(key).unwrap_or_default();
        let text = |value: Value| value.as_str().filter(|text| !text.is_empty()).map(String::from);
        let args = take("args");
        Self::Stdio {
            command: text(take("command")).unwrap_or_default(),
            args: args.as_array().into_iter().flatten().map(json::to_text).collect(),
            env: take("env").as_object().cloned().unwrap_or_default(),
            plugin_root: text(take("pluginRoot")),
            cwd: text(take("cwd")),
            rest,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Http(value) => value.clone(),
            Self::Stdio { command, args, env, plugin_root, cwd, rest } => {
                let mut out = rest.clone();
                out.insert("command".into(), command.as_str().into());
                out.insert("args".into(), args.clone().into());
                out.insert("env".into(), env.clone().into());
                for (key, value) in [("pluginRoot", plugin_root), ("cwd", cwd)] {
                    if let Some(value) = value {
                        out.insert(key.into(), value.as_str().into());
                    }
                }
                Value::Object(out)
            }
        }
    }

    /// ts: container/agent-runner/src/plugin-mcp.ts#resolvePluginServer
    ///
    /// What a server that came inside a plugin was promised:
    ///
    /// - `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` are filled in, once, in args, env values and
    ///   cwd. Never in the command: the host refuses that when it stamps the server.
    /// - A `./` command or cwd is relative to the plugin.
    /// - Both variables are in its environment, and its own env cannot replace them.
    ///
    /// Every other server passes through untouched.
    pub fn resolve_plugin(self) -> Self {
        let Self::Stdio { command, args, env, plugin_root: Some(root), cwd, rest } = self else { return self };
        let data = plugin_data_dir(&root);
        let expand = |text: &str| text.replace("${PLUGIN_ROOT}", &root).replace("${PLUGIN_DATA}", &data);
        let from_root = |text: String| match text.strip_prefix("./") {
            Some(relative) => normal(&Path::new(&root).join(relative.trim_start_matches('/'))),
            None => text,
        };
        let mut env: Map<String, Value> =
            env.into_iter().map(|(key, value)| (key, expand(&json::to_text(&value)).into())).collect();
        env.insert("PLUGIN_ROOT".into(), root.as_str().into());
        env.insert("PLUGIN_DATA".into(), data.as_str().into());
        Self::Stdio {
            command: from_root(command),
            args: args.iter().map(|arg| expand(arg)).collect(),
            env,
            plugin_root: None,
            // Filled in before it is resolved, so no placeholder is left in the path.
            cwd: cwd.map(|cwd| from_root(expand(&cwd))),
            rest,
        }
    }

    /// ts: container/agent-runner/src/providers/cwd-shim.ts#shimCwd
    ///
    /// Claude's stdio servers have no working directory, so one that needs it starts through
    /// a shell that changes there first.
    pub fn without_cwd(self) -> Self {
        match self {
            Self::Stdio { command, args, env, plugin_root, cwd: Some(cwd), rest } => {
                let mut argv = cwd_wrapped_argv(&cwd, &command, &args).into_iter();
                let command = argv.next().unwrap_or_default();
                Self::Stdio { command, args: argv.collect(), env, plugin_root, cwd: None, rest }
            }
            server => server,
        }
    }
}

/// ts: container/agent-runner/src/providers/cwd-shim.ts#cwdWrappedArgv
///
/// Everything travels as a positional parameter, never inside the shell string, so no value
/// can inject shell syntax. The folder is absolute, so `cd` cannot take it for a flag.
pub fn cwd_wrapped_argv(cwd: &str, command: &str, args: &[String]) -> Vec<String> {
    let fixed = ["/bin/sh", "-c", "cd \"$0\" && exec \"$@\"", cwd, command];
    fixed.into_iter().map(String::from).chain(args.iter().cloned()).collect()
}

/// `plugins/<name>` and `plugin-data/<name>` are siblings in the group's folder.
fn plugin_data_dir(root: &str) -> String {
    let root = Path::new(root);
    let group = root.parent().and_then(Path::parent).unwrap_or(Path::new("."));
    normal(&group.join("plugin-data").join(root.file_name().unwrap_or_default()))
}

/// The path without `.` and `..`, as `path.join` leaves it.
fn normal(path: &Path) -> String {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            Component::ParentDir if out.has_root() => {}
            part => out.push(part),
        }
    }
    out.to_string_lossy().into_owned()
}
