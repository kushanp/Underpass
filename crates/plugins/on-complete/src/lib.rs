#![forbid(unsafe_code)]
use underpass_plugin::{Event, HostCtx, Plugin, PluginInfo, Registrar, Result};
use underpass_model::Command;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
};

#[derive(Default)]
pub struct Builtin {
    pub destination: Option<String>,
    pub program: Option<String>,
    pending: BTreeMap<i64, String>,
    jobs: Vec<(i64, mpsc::Receiver<bool>)>,
}
impl Builtin {
    pub fn new(destination: Option<String>, program: Option<String>) -> Self {
        Self {
            destination,
            program,
            ..Default::default()
        }
    }
    fn marker(id: i64) -> String {
        format!("completion/{id}")
    }
    fn launch(&mut self, id: i64, ctx: &mut HostCtx) -> Result<()> {
        let marker = Self::marker(id);
        let Some(program) = self.program.clone() else {
            return ctx.set_setting(&marker, b"done");
        };
        let Some(view) = ctx.torrent(id) else {
            return Ok(());
        };
        let root = PathBuf::from(view.directory);
        let path = match view.files {
            [file] => root.join(file),
            [first, ..] => first
                .split(['/', '\\'])
                .next()
                .filter(|s| view.files.iter().all(|f| Path::new(f).starts_with(s)))
                .map_or(root.clone(), |s| root.join(s)),
            [] => root,
        };
        // An external process cannot participate in a SQLite transaction. Claim before dispatch
        // so a crash after CreateProcess cannot execute the user's program a second time.
        ctx.set_setting(&marker, b"claimed")?;
        let (tx, rx) = mpsc::sync_channel(1);
        ctx.spawn_blocking(move || {
            use std::process::{Command, Stdio};
            let mut child = Command::new(program);
            child
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                child.creation_flags(0x0800_0000);
            }
            let _ = tx.send(child.spawn().is_ok());
        })?;
        self.jobs.push((id, rx));
        Ok(())
    }
    fn completed(&mut self, id: i64, ctx: &mut HostCtx) -> Result<()> {
        let marker = Self::marker(id);
        if ctx.setting(&marker)?.is_some_and(|v| !v.is_empty()) {
            return Ok(());
        }
        if let Some(dir) = self.destination.as_ref().filter(|dir| {
            ctx.torrent(id)
                .is_some_and(|v| Path::new(v.directory) != Path::new(dir))
        }) {
            ctx.set_setting(&marker, b"moving")?;
            ctx.submit(Command::SetLocation {
                id,
                dir: dir.clone(),
            })?;
            self.pending.insert(id, dir.clone());
            Ok(())
        } else {
            self.launch(id, ctx)
        }
    }
    fn handle(&mut self, event: &Event, ctx: &mut HostCtx) -> Result<()> {
        match *event {
            Event::Completed(id) => self.completed(id, ctx)?,
            Event::Added(id) if ctx.setting(&Self::marker(id))?.as_deref() == Some(b"moving") => {
                if let Some(dir) = &self.destination {
                    if ctx
                        .torrent(id)
                        .is_some_and(|v| Path::new(v.directory) != Path::new(dir))
                    {
                        ctx.submit(Command::SetLocation {
                            id,
                            dir: dir.clone(),
                        })?;
                    }
                    self.pending.insert(id, dir.clone());
                }
            }
            Event::Removed(id) => {
                self.pending.remove(&id);
                ctx.set_setting(&Self::marker(id), b"")?;
            }
            _ => {}
        }
        Ok(())
    }
}
/// A destination must be an absolute folder, and the program an existing
/// executable named by an absolute path.
fn check(key: &str, value: &str) -> Result<()> {
    let path = Path::new(value);
    if key == "program"
        && (!path.is_absolute()
            || !path.is_file()
            || cfg!(windows) && !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
    {
        return Err("choose an executable file for the completion program".into());
    }
    if !path.is_absolute() {
        return Err("choose an absolute folder path".into());
    }
    Ok(())
}

impl Plugin for Builtin {
    fn settings(&self) -> &'static [underpass_plugin::Setting] {
        &[
            underpass_plugin::Setting {
                key: "destination",
                label: "Move completed data to",
                kind: underpass_plugin::SettingKind::Folder,
            },
            underpass_plugin::Setting {
                key: "program",
                label: "Completion program",
                kind: underpass_plugin::SettingKind::File {
                    description: "Programs",
                    pattern: "*.exe",
                },
            },
        ]
    }
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "on-complete",
            name: "On completion",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: false,
        }
    }
    fn init(&mut self, _: &mut Registrar, ctx: &mut HostCtx) -> Result<()> {
        for (key, option) in [
            ("destination", &mut self.destination),
            ("program", &mut self.program),
        ] {
            if option.is_none() {
                *option = ctx
                    .setting(key)?
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(|_| "invalid completion setting")?
                    .filter(|s| !s.is_empty());
            }
            if let Some(value) = option {
                check(key, value)?;
                ctx.set_setting(key, value.as_bytes())?;
            }
        }
        Ok(())
    }
    fn validate_setting(&self, key: &str, value: &str) -> Result<()> {
        check(key, value)
    }
    fn on_event(&mut self, event: &Event, ctx: &mut HostCtx) {
        if self.handle(event, ctx).is_err() {
            ctx.log("could not dispatch completion action", None, None);
        }
    }
    fn tick(&mut self, ctx: &mut HostCtx) {
        let ready: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&id, dir)| {
                ctx.torrent(id)
                    .filter(|v| Path::new(v.directory) == Path::new(dir))
                    .map(|_| id)
            })
            .collect();
        for id in ready {
            self.pending.remove(&id);
            if self.launch(id, ctx).is_err() {
                ctx.log("completion program dispatch failed", None, None);
            }
        }
        self.jobs.retain(|(id, rx)| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            result => {
                let ok = matches!(result, Ok(true));
                if !ok {
                    ctx.log("could not start completion program", None, None);
                }
                let _ = ctx.set_setting(&Self::marker(*id), if ok { b"done" } else { b"failed" });
                false
            }
        });
    }
}
