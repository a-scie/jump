// Copyright 2022 Science project contributors.
// Licensed under the Apache License, Version 2.0 (see LICENSE).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::{Debug, Display, Formatter};
use std::fs::Permissions;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Child;

use indexmap::IndexMap;
use logging_timer::time;
use serde::Deserialize;

use crate::atomic::{Target, atomic_path};
use crate::cmd_env::{ParsedEnv, parse_scie_env_placeholder, prepare_env};
use crate::config::{Brake, CmdDesc, Config, Fmt};
use crate::installer::{FileSource, install};
use crate::lift::{File, Lift};
use crate::placeholders::{self, Item, Placeholder, ScieBindingEnv};
use crate::process::{EnvVar, Process};
use crate::{CurrentExe, EnvVars, Jump, Source, config, fingerprint};

#[cfg(all(
    target_os = "linux",
    target_arch = "arm",
    target_pointer_width = "32",
    target_endian = "little"
))]
pub const ARCH: &str = "armv7l";

#[cfg(not(all(
    target_os = "linux",
    target_arch = "arm",
    target_pointer_width = "32",
    target_endian = "little"
)))]
pub const ARCH: &str = env::consts::ARCH;

fn expanduser(path: &Path) -> Result<PathBuf, String> {
    if !path
        .to_str()
        .ok_or_else(|| {
            format!(
                "Failed to decode the path {} as utf-8 bytes",
                path.display()
            )
        })?
        .contains('~')
    {
        return Ok(path.to_path_buf());
    }

    let home_dir = dirs::home_dir()
        .ok_or_else(|| format!("Failed to expand home dir in path {}", path.display()))?;
    let mut components = Vec::new();
    for path_component in path.components() {
        match path_component {
            Component::Normal(component) if OsStr::new("~") == component => {
                for home_dir_component in home_dir.components() {
                    components.push(home_dir_component)
                }
            }
            component => components.push(component),
        }
    }
    Ok(components.into_iter().collect())
}

fn path_to_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("Failed to decode {} as a utf-8 path name", path.display()))
}

#[derive(Clone, Debug)]
struct LiftManifest {
    dst: PathBuf,
    config: Config,
    hash: Option<String>,
}

impl LiftManifest {
    fn new(jump: Jump, lift: Lift) -> Self {
        let config = config(jump, lift);
        Self {
            dst: PathBuf::new(),
            config,
            hash: None,
        }
    }

    fn hash(&mut self) -> Result<&str, String> {
        if self.hash.is_none() {
            let mut content: Vec<u8> = Vec::with_capacity(usize::from(u16::MAX));
            self.serialize(&mut content)?;
            self.hash = Some(fingerprint::digest(&content));
        }
        Ok(self
            .hash
            .as_deref()
            .expect("Hash was calculated above or we never reach here."))
    }

    fn install(&self) -> Result<(), String> {
        atomic_path(&self.dst, Target::File, |path| {
            self.serialize(
                &mut std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map_err(|e| {
                        format!(
                            "Failed top open lift manifest at {path} for writing: {e}",
                            path = self.dst.display()
                        )
                    })?,
            )
        })?;
        Ok(())
    }

    fn serialize<W: Write>(&self, dst: &mut W) -> Result<(), String> {
        self.config
            .serialize(dst, Fmt::new().trailing_newline(true).pretty(true))
    }
}

#[derive(Clone, Debug)]
struct ScieJump {
    dst: PathBuf,
    src: PathBuf,
    size: u32,
}

impl ScieJump {
    #[cfg(windows)]
    fn executable_permissions() -> Option<Permissions> {
        None
    }

    #[cfg(unix)]
    fn executable_permissions() -> Option<Permissions> {
        use std::os::unix::fs::PermissionsExt;
        Some(Permissions::from_mode(0o755))
    }

    fn install(&self) -> Result<(), String> {
        atomic_path(&self.dst, Target::File, |path| {
            let src = std::fs::File::open(&self.src).map_err(|e| {
                format!(
                    "Failed top open scie-jump at {path} for reading: {e}",
                    path = self.src.display()
                )
            })?;
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|e| {
                    format!(
                        "Failed top open scie-jump at {path} for writing: {e}",
                        path = self.dst.display()
                    )
                })?;
            if let Some(permissions) = Self::executable_permissions() {
                dst.set_permissions(permissions).map_err(|e| {
                    format!(
                        "Failed to set executable permissions on {dst}: {e}",
                        dst = self.dst.display()
                    )
                })?;
            }
            std::io::copy(&mut src.take(u64::from(self.size)), &mut dst).map_err(|e| {
                format!(
                    "Failed to copy the scie-jump from {src} to {dst}: {e}",
                    src = self.src.display(),
                    dst = self.dst.display()
                )
            })
        })?;
        Ok(())
    }
}

pub(crate) struct LoadProcess {
    lift_manifest: Option<LiftManifest>,
    scie_jump: Option<ScieJump>,
    process: Process,
}

impl LoadProcess {
    pub(crate) fn spawn_stdout(&self, args: &[&str]) -> Result<Child, String> {
        if let Some(ref lift_manifest) = self.lift_manifest {
            lift_manifest.install()?;
        }
        if let Some(ref scie_jump) = self.scie_jump {
            scie_jump.install()?;
        }
        self.process.spawn_stdout(args)
    }

    pub(crate) fn exe(&self) -> &OsStr {
        self.process.exe.as_os_str()
    }
}

impl Debug for LoadProcess {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadProcess")
            .field("process", &self.process)
            .finish()
    }
}

// The two largest variants are Install at ~136 bytes and LoadAndInstall at ~616 bytes.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum FileEntry {
    Skip(u64),
    Install((File, PathBuf)),
    LoadAndInstall((LoadProcess, File, PathBuf)),
    ScieTote((File, Vec<(File, PathBuf)>)),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Binding {
    name: String,
    target: PathBuf,
    process: Process,
}

#[derive(Clone, Debug)]
enum BindingError {
    Break(String),
    Other(String),
}

impl BindingError {
    fn into_string(self) -> String {
        match self {
            BindingError::Break(msg) | BindingError::Other(msg) => msg,
        }
    }
}

impl Display for BindingError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let (prefix, msg) = match self {
            BindingError::Break(msg) => ("Binding Break", msg),
            BindingError::Other(msg) => ("Binding Error", msg),
        };
        write!(f, "{prefix}: {msg}")
    }
}

impl Binding {
    fn execute<F>(
        &self,
        brakes: Option<&IndexMap<String, Brake>>,
        install_required_files: &mut F,
    ) -> Result<HashMap<String, String>, String>
    where
        F: FnMut() -> Result<(), String>,
    {
        if let Some(env) = atomic_path(&self.target, Target::File, |env_file| {
            trace!("Installing boot binding {binding:#?}", binding = self);
            install_required_files()?;

            let result = self.process.execute(
                None,
                vec![
                    ("SCIE_BINDING_ENV".into(), Some(env_file.into())),
                    (
                        "SCIE_BINDING_JSON".into(),
                        Some(env_file.with_extension("json").into()),
                    ),
                ],
            );

            match result {
                Err(err) => Err(format!("Failed to launch boot binding: {err}")),
                Ok(exit_status) if !exit_status.success() => {
                    Err(format!("Boot binding command failed: {exit_status}"))
                }
                _ => std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(env_file)
                    .map_err(|e| {
                        format!(
                            "Failed to touch env file {path}: {e}",
                            path = env_file.display()
                        )
                    }),
            }?;
            // We eagerly load the env file before we exit the lock such that malformed env files
            // are detected and the lock is not poisoned.
            self.load_env_file(env_file, brakes)
                .map_err(BindingError::into_string)
        })? {
            Ok(env)
        } else {
            self.load_env(brakes, install_required_files)
        }
    }

    #[time("debug", "Binding::{}")]
    fn load_env<F>(
        &self,
        brakes: Option<&IndexMap<String, Brake>>,
        install_required_files: &mut F,
    ) -> Result<HashMap<String, String>, String>
    where
        F: FnMut() -> Result<(), String>,
    {
        match self.load_env_file(&self.target, brakes) {
            Ok(binding) => Ok(binding),
            Err(BindingError::Other(msg)) => Err(msg),
            Err(BindingError::Break(msg)) => match std::fs::remove_file(&self.target) {
                Err(err) if err.kind() != ErrorKind::NotFound => Err(format!(
                    "Problem re-creating broken binding for {name}: {err}",
                    name = self.name
                )),
                _ => {
                    debug!(
                        "Re-creating broken binding for '{name}': {msg}",
                        name = self.name
                    );
                    self.execute(brakes, install_required_files)
                }
            },
        }
    }

    fn apply_brake(&self, key: &str, value: &str, brake: &Brake) -> Result<(), BindingError> {
        let path = Path::new(&value);
        let r#break = match brake {
            Brake::Dir if !path.is_dir() => Some(format!(
                "Breaking binding for '{name}' because {key}={path} is not a directory.",
                name = self.name,
                path = path.display()
            )),
            Brake::File if !path.is_file() => Some(format!(
                "Breaking binding for '{name}' because {key}={path} is not a file.",
                name = self.name,
                path = path.display()
            )),
            Brake::Exists if !path.exists() => Some(format!(
                "Breaking binding for '{name}' because {key}={path} does not exist.",
                name = self.name,
                path = path.display()
            )),
            _ => None,
        };
        if let Some(r#break) = r#break {
            Err(BindingError::Break(r#break))
        } else {
            Ok(())
        }
    }

    #[time("debug", "Binding::{}")]
    fn load_env_file(
        &self,
        env_file: &Path,
        brakes: Option<&IndexMap<String, Brake>>,
    ) -> Result<HashMap<String, String>, BindingError> {
        let mut env = HashMap::new();
        let json_env_file = env_file.with_extension("json");
        if json_env_file.is_file() {
            #[derive(Deserialize)]
            struct Binding<'a> {
                #[serde(borrow)]
                key: Cow<'a, str>,
                #[serde(borrow)]
                value: Cow<'a, str>,
                brake: Option<Brake>,
            }
            let contents = std::fs::read_to_string(&json_env_file).map_err(|e| {
                BindingError::Other(format!(
                    "Failed to read binding env from {env_file}: {e}",
                    env_file = json_env_file.display()
                ))
            })?;
            let bindings: Vec<Binding> = serde_json::from_str(&contents).map_err(|err| {
                BindingError::Other(format!(
                    "Failed to decode JSON env file {path}: {err}",
                    path = json_env_file.display()
                ))
            })?;
            for binding in bindings {
                if let Some(brake) = binding
                    .brake
                    .as_ref()
                    .or_else(|| brakes.and_then(|brakes| brakes.get(binding.key.as_ref())))
                {
                    self.apply_brake(binding.key.as_ref(), binding.value.as_ref(), brake)?;
                }
                env.insert(binding.key.to_string(), binding.value.to_string());
            }
        } else {
            let contents = std::fs::read_to_string(env_file).map_err(|e| {
                BindingError::Other(format!(
                    "Failed to read binding env from {env_file}: {e}",
                    env_file = env_file.display()
                ))
            })?;
            for line in contents.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let mut components = trimmed.splitn(2, '=');
                    let key = components.next().ok_or_else(|| {
                        BindingError::Other(format!(
                            "The non-empty line {line} must contain at least an env var name."
                        ))
                    })?;
                    let value = components.next().unwrap_or("");
                    if let Some(brakes) = brakes
                        && let Some(brake) = brakes.get(key)
                    {
                        self.apply_brake(key, value, brake)?;
                    }
                    env.insert(key.to_string(), value.to_string());
                }
            }
        }
        Ok(env)
    }
}

pub(crate) struct SelectedCmd {
    pub(crate) process: Process,
    pub(crate) files: Vec<FileEntry>,
    pub(crate) argv1_consumed: bool,
}

#[derive(Debug)]
pub(crate) struct Context<'a> {
    scie: &'a CurrentExe,
    lift: &'a Lift,
    base: PathBuf,
    file_source: &'a mut FileSource,
    files_by_name: HashMap<&'a str, &'a File>,
    replacements: HashSet<&'a File>,
    lift_manifest: LiftManifest,
    lift_manifest_dependants: HashSet<Process>,
    lift_manifest_installed: bool,
    scie_jump: ScieJump,
    scie_jump_dependants: HashSet<Process>,
    scie_jump_installed: bool,
    bound: HashMap<String, HashMap<String, String>>,
    installed: HashSet<File>,
    ambient_env: IndexMap<OsString, OsString>,
}

impl<'a> Context<'a> {
    #[time("debug", "Context::{}")]
    fn new(
        scie: &'a CurrentExe,
        jump: &'a Jump,
        lift: &'a Lift,
        file_source: &'a mut FileSource,
        ambient_env: IndexMap<OsString, OsString>,
    ) -> Result<Self, String> {
        let mut files_by_name = HashMap::new();
        for file in &lift.files {
            files_by_name.insert(file.name.as_str(), file);
            if let Some(key) = file.key.as_ref() {
                files_by_name.insert(key.as_str(), file);
            }
        }
        let base = if let Some(base) = ambient_env.get(OsStr::new("SCIE_BASE")) {
            PathBuf::from(base)
        } else if let Some(base) = &lift.base {
            PathBuf::from(base)
        } else if let Some(dir) = dirs::cache_dir() {
            dir.join("nce")
        } else {
            PathBuf::from("~/.nce")
        };
        let base = expanduser(base.as_path())?;
        let mut context = Context {
            scie,
            lift,
            base,
            file_source,
            files_by_name,
            replacements: HashSet::new(),
            lift_manifest: LiftManifest::new(jump.clone(), lift.clone()),
            lift_manifest_dependants: HashSet::new(),
            lift_manifest_installed: false,
            scie_jump: ScieJump {
                dst: PathBuf::new(), // N.B.: We replace this empty value below.
                src: scie.exe.clone(),
                size: jump.size,
            },
            scie_jump_dependants: HashSet::new(),
            scie_jump_installed: false,
            bound: HashMap::new(),
            installed: HashSet::new(),
            ambient_env,
        };

        // Now patch up the base and the lift path (which is derived from it) with any placeholder
        // resolving that may be required.
        let (parsed_base, needs_lift_manifest, needs_scie_jump) = context.reify_string(
            None,
            &context
                .base
                .clone()
                .into_os_string()
                .into_string()
                .map_err(|e| {
                    format!("Failed to interpret the scie.lift.base as a utf-8 string: {e:?}")
                })?,
        )?;
        if needs_lift_manifest || needs_scie_jump {
            return Err(format!(
                "The scie.lift.base cannot use the placeholders {{scie.jump}} or {{scie.lift}} \
                since those placeholders are calculated from the resolved location of the \
                scie.lift.base, given: {base}",
                base = context.base.display()
            ));
        }
        context.base = PathBuf::from(parsed_base);
        context.lift_manifest.dst = context
            .base
            .join(context.lift_manifest.hash()?)
            .join("lift.json");

        let mut scie_jump_dst = context.base.join("scie-jumps");
        if let Some(hash) = jump.hash.as_deref() {
            scie_jump_dst = scie_jump_dst.join(hash)
        } else {
            scie_jump_dst = scie_jump_dst.join(jump.version.to_string())
        };
        context.scie_jump.dst = scie_jump_dst.join("scie-jump");

        Ok(context)
    }

    fn prepare_process(&mut self, cmd: &'a impl CmdDesc) -> Result<Process, String> {
        let mut env = prepare_env(cmd, &self.ambient_env)?;
        let mut needs_lift_manifest = false;
        let mut needs_scie_jump = false;
        let (exe, needs_manifest, needs_jump) = self.reify_string(Some(&env), cmd.exe())?;
        needs_lift_manifest |= needs_manifest;
        needs_scie_jump |= needs_jump;

        let mut args = vec![];
        for arg in cmd.args() {
            let (reified_arg, needs_manifest, needs_jump) = self.reify_string(Some(&env), arg)?;
            needs_lift_manifest |= needs_manifest;
            needs_scie_jump |= needs_jump;
            args.push(reified_arg.into());
        }
        let mut vars = vec![];
        for (key, value) in cmd.env().iter() {
            let final_value = match value {
                Some(val) => {
                    let (reified_value, needs_manifest, needs_jump) =
                        self.reify_string(Some(&env), val)?;
                    needs_lift_manifest |= needs_manifest;
                    needs_scie_jump |= needs_jump;
                    match key {
                        config::EnvVar::Default(name) => {
                            if !env.contains_key(name) {
                                env.insert(name.to_owned(), reified_value.clone());
                            }
                        }
                        config::EnvVar::Replace(name) => {
                            env.insert(name.to_owned(), reified_value.clone());
                        }
                    }
                    Some(reified_value)
                }
                None => None,
            };
            vars.push(EnvVar::try_from((key, final_value))?);
        }

        let process = Process {
            ambient_env: self
                .ambient_env
                .iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect::<Vec<_>>(),
            env: EnvVars { vars },
            exe: exe.into(),
            args,
        };
        if needs_lift_manifest {
            self.lift_manifest_dependants.insert(process.clone());
        }
        if needs_scie_jump {
            self.scie_jump_dependants.insert(process.clone());
        }
        Ok(process)
    }

    fn prepare(&mut self, cmd: &'a impl CmdDesc) -> Result<(Process, Vec<FileEntry>), String> {
        let process = self.prepare_process(cmd)?;

        let mut load_entries = vec![];
        for file in &self.lift.files {
            if self.replacements.contains(&file)
                && !self.installed.contains(file)
                && let Source::LoadBinding(binding_name) = &file.source
            {
                let path = self.get_path(file);
                let file_source_process = self.prepare_process(
                    self.lift
                        .boot
                        .bindings
                        .get(binding_name)
                        .ok_or_else(|| format!("No boot binding named {binding_name}."))?,
                )?;

                let lift_manifest = if !self.lift_manifest_installed
                    && self.lift_manifest_dependants.contains(&file_source_process)
                {
                    Some(self.lift_manifest.clone())
                } else {
                    None
                };

                let scie_jump = if !self.scie_jump_installed
                    && self.scie_jump_dependants.contains(&file_source_process)
                {
                    Some(self.scie_jump.clone())
                } else {
                    None
                };

                load_entries.push(FileEntry::LoadAndInstall((
                    LoadProcess {
                        lift_manifest,
                        scie_jump,
                        process: file_source_process,
                    },
                    file.clone(),
                    path,
                )))
            }
        }

        let mut scie_tote = vec![];
        let mut file_entries = vec![];
        for (index, file) in self.lift.files.iter().enumerate() {
            if self.replacements.contains(&file) && !self.installed.contains(file) {
                let path = self.get_path(file);
                if file.size == 0 {
                    scie_tote.push((file.clone(), path));
                } else if Source::Scie == file.source {
                    file_entries.push(FileEntry::Install((file.clone(), path)));
                }
            } else if index < self.lift.files.len() - 1 || scie_tote.is_empty() {
                file_entries.push(FileEntry::Skip(if file.source == Source::Scie {
                    file.size
                } else {
                    0
                }))
            }
        }
        if !scie_tote.is_empty() {
            let tote_file = self
                .lift
                .files
                .last()
                .ok_or_else(|| {
                    format!(
                        "The lift manifest contains scie-tote entries (0 size) but no scie-tote \
                        holder:\n{files:#?}",
                        files = self.lift.files
                    )
                })?
                .clone();
            file_entries.push(FileEntry::ScieTote((tote_file, scie_tote)));
        }

        // Load external files last since these may need files in the scie itself to 1st be
        // extracted for use in the load process.
        file_entries.append(&mut load_entries);

        Ok((process, file_entries))
    }

    fn select_cmd(
        &mut self,
        name: &str,
        argv1_consumed: bool,
    ) -> Result<Option<SelectedCmd>, String> {
        if let Some(cmd) = self.lift.boot.commands.get(name) {
            let (process, files) = self.prepare(cmd)?;
            self.maybe_install_lift_manifest(&process)?;
            self.maybe_install_scie_jump(&process)?;
            return Ok(Some(SelectedCmd {
                process,
                files,
                argv1_consumed,
            }));
        }
        Ok(None)
    }

    fn select_command(&mut self, scie_name: &str) -> Result<SelectedCmd, String> {
        // Forced command.
        if let Some(cmd) = self.ambient_env.get(OsStr::new("SCIE_BOOT")) {
            let name = cmd.to_owned().into_string().map_err(|value| {
                format!("Failed to decode environment variable SCIE_BOOT: {value:?}")
            })?;
            if let Some(selected_cmd) = self.select_cmd(&name, false)? {
                return Ok(selected_cmd);
            } else {
                return Err(format!(
                    "`SCIE_BOOT={name}` was found in the environment but \"{name}\" does \
                        not correspond to any {scie_name} commands."
                ));
            }
        }

        // Default command.
        if let Some(selected_cmd) = self.select_cmd("", false)? {
            return Ok(selected_cmd);
        }

        // BusyBox style where basename indicates command name.
        if let Some(name) = self.scie.name()
            && let Some(selected_command) = self.select_cmd(name, false)?
        {
            return Ok(selected_command);
        }

        // BusyBox style where 1st arg indicates command name.
        if let Some(argv1) = env::args().nth(1)
            && let Some(selected_cmd) = self.select_cmd(&argv1, true)?
        {
            return Ok(selected_cmd);
        }

        Err("Could not determine which command to run.".to_string())
    }

    fn get_path(&self, file: &File) -> PathBuf {
        self.base.join(&file.hash).join(&file.name)
    }

    fn get_bindings_dir(&mut self) -> Result<PathBuf, String> {
        let hash = self.lift_manifest.hash()?;
        Ok(self.base.join(hash).join("bindings"))
    }

    fn maybe_install_lift_manifest(&mut self, process: &Process) -> Result<(), String> {
        if !self.lift_manifest_installed && self.lift_manifest_dependants.contains(process) {
            self.lift_manifest.install()?;
            self.lift_manifest_installed = true;
        }
        Ok(())
    }

    fn maybe_install_scie_jump(&mut self, process: &Process) -> Result<(), String> {
        if !self.scie_jump_installed && self.scie_jump_dependants.contains(process) {
            self.scie_jump.install()?;
            self.scie_jump_installed = true;
        }
        Ok(())
    }

    fn parse_env(
        &mut self,
        cmd_env: Option<&IndexMap<String, String>>,
        env_var: &str,
    ) -> Result<(ParsedEnv, bool, bool), String> {
        let (parsed_env, needs_lift_manifest, needs_scie_jump) =
            self.reify_string(cmd_env, env_var)?;
        Ok((
            parse_scie_env_placeholder(&parsed_env)?,
            needs_lift_manifest,
            needs_scie_jump,
        ))
    }

    fn bind(&mut self, name: &str) -> Result<HashMap<String, String>, String> {
        if let Some(bindings) = self.bound.get(name) {
            Ok(bindings.clone())
        } else {
            let binding = self
                .lift
                .boot
                .bindings
                .get(name)
                .ok_or_else(|| format!("No boot binding named {name}."))?;
            let (process, files) = self.prepare(binding)?;
            let process_hash = process.fingerprint()?;
            let boot_binding = Binding {
                name: name.to_string(),
                target: self
                    .base
                    .join(self.lift_manifest.hash()?)
                    .join("locks")
                    .join(format!("{name}-{process_hash}")),
                process,
            };
            let mut install_required_files = || {
                self.maybe_install_lift_manifest(&boot_binding.process)?;
                self.maybe_install_scie_jump(&boot_binding.process)?;
                install(self.file_source, files.as_slice())
            };
            let binding_env =
                boot_binding.execute(Some(&binding.brakes), &mut install_required_files)?;
            self.bound.insert(name.to_string(), binding_env.clone());
            for file_entry in files {
                match file_entry {
                    FileEntry::Skip(_) => {}
                    FileEntry::Install((file, _)) => {
                        self.installed.insert(file);
                    }
                    FileEntry::LoadAndInstall((_, file, _)) => {
                        self.installed.insert(file);
                    }
                    FileEntry::ScieTote((_, tote_entries)) => {
                        for (file, _) in tote_entries {
                            self.installed.insert(file);
                        }
                    }
                }
            }
            Ok(binding_env)
        }
    }

    fn reify_string(
        &mut self,
        cmd_env: Option<&IndexMap<String, String>>,
        value: &str,
    ) -> Result<(String, bool, bool), String> {
        let mut reified = String::with_capacity(value.len());
        let mut lift_manifest_required = false;
        let mut scie_jump_required = false;

        let parsed = placeholders::parse(value)?;
        for item in &parsed.items {
            match item {
                Item::LeftBrace => reified.push('{'),
                Item::Text(text) => reified.push_str(text),
                Item::Placeholder(Placeholder::FileHash(name)) => {
                    let (parsed_name, needs_manifest, needs_jump) =
                        self.reify_string(cmd_env, name)?;
                    lift_manifest_required |= needs_manifest;
                    scie_jump_required |= needs_jump;
                    let file = self
                        .files_by_name
                        .get(parsed_name.as_str())
                        .ok_or_else(|| {
                            format!("No file named {parsed_name} is stored in this scie.")
                        })?;
                    reified.push_str(&file.hash);
                }
                Item::Placeholder(Placeholder::FileName(name)) => {
                    let (parsed_name, needs_manifest, needs_jump) =
                        self.reify_string(cmd_env, name)?;
                    lift_manifest_required |= needs_manifest;
                    scie_jump_required |= needs_jump;
                    let file = self
                        .files_by_name
                        .get(parsed_name.as_str())
                        .ok_or_else(|| {
                            format!("No file named {parsed_name} is stored in this scie.")
                        })?;
                    let path = self.get_path(file);
                    reified.push_str(path_to_str(&path)?);
                    self.replacements.insert(file);
                }
                Item::Placeholder(Placeholder::Env(env_var)) => {
                    let (parsed_env, needs_manifest, needs_jump) =
                        self.parse_env(cmd_env, env_var)?;
                    lift_manifest_required |= needs_manifest;
                    scie_jump_required |= needs_jump;
                    let value = if let Some(val) = cmd_env
                        .and_then(|e| e.get(&parsed_env.name))
                        .map(String::to_owned)
                        .or_else(|| {
                            self.ambient_env
                                .get(&OsString::from(&parsed_env.name))
                                .and_then(|val| val.clone().into_string().ok())
                        }) {
                        let (parsed_value, needs_manifest, needs_jump) =
                            self.reify_string(cmd_env, &val)?;
                        lift_manifest_required |= needs_manifest;
                        scie_jump_required |= needs_jump;
                        parsed_value
                    } else {
                        parsed_env.default.unwrap_or_default()
                    };
                    reified.push_str(&value)
                }
                Item::Placeholder(Placeholder::UserCacheDir(fallback)) => {
                    let (parsed_fallback, needs_manifest, needs_jump) =
                        self.reify_string(cmd_env, fallback)?;
                    lift_manifest_required |= needs_manifest;
                    scie_jump_required |= needs_jump;
                    reified.push_str(if let Some(user_cache_dir) = dirs::cache_dir() {
                        user_cache_dir.into_os_string().into_string().map_err(|e| {
                            format!("Could not interpret the user cache directory as a utf-8 string: {e:?}")
                        })?
                    } else {
                        parsed_fallback
                    }.as_str())
                }
                Item::Placeholder(Placeholder::Scie) => {
                    reified.push_str(path_to_str(self.scie.exe.as_path())?)
                }
                Item::Placeholder(Placeholder::ScieArgv0) => {
                    reified.push_str(path_to_str(self.scie.invoked_as.as_path())?)
                }
                Item::Placeholder(Placeholder::ScieBase) => {
                    reified.push_str(path_to_str(&self.base)?)
                }
                Item::Placeholder(Placeholder::ScieBindings) => {
                    reified.push_str(path_to_str(self.get_bindings_dir()?.as_path())?);
                }
                Item::Placeholder(Placeholder::ScieBindingCmd(name)) => {
                    self.bind(name)?;
                    reified.push_str(path_to_str(self.get_bindings_dir()?.as_path())?);
                }
                Item::Placeholder(Placeholder::ScieBindingEnv(ScieBindingEnv {
                    binding,
                    env: env_var,
                })) => {
                    let binding_env = self.bind(binding)?;
                    let (parsed_env, needs_manifest, needs_jump) =
                        self.parse_env(cmd_env, env_var)?;
                    lift_manifest_required |= needs_manifest;
                    scie_jump_required |= needs_jump;
                    let value = binding_env
                        .get(&parsed_env.name)
                        .map(String::to_owned)
                        .or(parsed_env.default)
                        .unwrap_or_default();
                    reified.push_str(&value)
                }
                Item::Placeholder(Placeholder::ScieJump) => {
                    scie_jump_required = true;
                    reified.push_str(path_to_str(&self.scie_jump.dst)?);
                }
                Item::Placeholder(Placeholder::ScieLift) => {
                    lift_manifest_required = true;
                    reified.push_str(path_to_str(&self.lift_manifest.dst)?);
                }
                Item::Placeholder(Placeholder::SciePlatform) => reified
                    .push_str(format!("{os}-{arch}", os = env::consts::OS, arch = ARCH).as_str()),
                Item::Placeholder(Placeholder::SciePlatformArch) => reified.push_str(ARCH),
                Item::Placeholder(Placeholder::SciePlatformOs) => reified.push_str(env::consts::OS),
            }
        }
        Ok((reified, lift_manifest_required, scie_jump_required))
    }
}

pub(crate) fn select_command(
    current_exe: &CurrentExe,
    jump: &Jump,
    lift: &Lift,
    file_source: &mut FileSource,
    ambient_env: IndexMap<OsString, OsString>,
) -> Result<SelectedCmd, String> {
    let mut context = Context::new(current_exe, jump, lift, file_source, ambient_env)?;
    context.select_command(lift.name.as_str())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use indexmap::IndexMap;
    use semver::Version;

    use super::Context;
    use crate::config::{ArchiveType, Boot, Cmd, Compression, FileType};
    use crate::installer::{FileSource, Scie};
    use crate::{CurrentExe, File, Jump, Lift, Process, Source, config, process};

    #[test]
    fn env() {
        let jump = Jump {
            size: 42,
            version: Version::new(0, 1, 0),
            hash: None,
        };
        let lift = Lift {
            name: "test".to_string(),
            description: None,
            base: Some(
                PathBuf::from("{scie.user.cache_dir={scie.env.USER_CACHE_DIR=/tmp/nce}}")
                    .join("example")
                    .into_os_string()
                    .into_string()
                    .unwrap(),
            ),
            load_dotenv: true,
            boot: Boot {
                commands: Default::default(),
                bindings: Default::default(),
            },
            files: vec![File {
                name: "file".to_string(),
                key: None,
                size: 37,
                hash: "def".to_string(),
                file_type: FileType::Blob,
                executable: None,
                eager_extract: false,
                source: Source::Scie,
            }],
            other: None,
        };

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        let mut file_source = FileSource::Scie(Scie::new(&current_exe.exe, &jump).unwrap());
        let mut context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            IndexMap::new(),
        )
        .unwrap();

        let mut env = IndexMap::new();
        assert_eq!(
            ("".to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__}")
                .unwrap()
        );

        env.clear();
        assert_eq!(
            ("default".to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__=default}")
                .unwrap()
        );

        env.clear();
        env.insert("__DNE__".to_owned(), "foo".to_owned());
        assert_eq!(
            ("foo".to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__=default}")
                .unwrap()
        );

        env.clear();
        assert_eq!(
            (scie.path().to_str().unwrap().to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={scie}}")
                .unwrap()
        );

        env.clear();
        let expected_scie_base = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp/nce"))
            .join("example");
        assert_eq!(
            (
                expected_scie_base
                    .clone()
                    .into_os_string()
                    .into_string()
                    .unwrap(),
                false,
                false
            ),
            context.reify_string(Some(&env), "{scie.base}").unwrap()
        );
        assert_eq!(
            (
                expected_scie_base
                    .join(context.lift_manifest.hash().unwrap())
                    .join("lift.json")
                    .to_str()
                    .unwrap()
                    .to_string(),
                true,
                false
            ),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={scie.lift}}")
                .unwrap()
        );
        assert_eq!(
            (
                expected_scie_base
                    .join("scie-jumps")
                    .join("0.1.0")
                    .join("scie-jump")
                    .to_str()
                    .unwrap()
                    .to_string(),
                false,
                true
            ),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={scie.jump}}")
                .unwrap()
        );

        let mut invalid_lift = lift.clone();
        invalid_lift.base = Some("{scie.lift}/circular".to_string());
        let mut file_source = FileSource::Scie(Scie::new(&current_exe.exe, &jump).unwrap());
        assert_eq!(
            "The scie.lift.base cannot use the placeholders {scie.jump} or {scie.lift} since those \
            placeholders are calculated from the resolved location of the scie.lift.base, given: \
            {scie.lift}/circular"
                .to_string(),
            Context::new(
                &CurrentExe::from_path(Path::new("scie_path")),
                &jump,
                &invalid_lift,
                &mut file_source,
                IndexMap::new()
            )
            .unwrap_err()
        );

        env.clear();
        assert_eq!(
            (
                expected_scie_base
                    .join("def")
                    .join("file")
                    .to_str()
                    .unwrap()
                    .to_string(),
                false,
                false
            ),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={file}}")
                .unwrap()
        );

        env.clear();
        assert_eq!(
            ("42".to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={scie.env.__DNE2__=42}}")
                .unwrap()
        );

        env.clear();
        env.insert("__DNE2__".to_owned(), "bar".to_owned());
        assert_eq!(
            ("bar".to_string(), false, false),
            context
                .reify_string(Some(&env), "{scie.env.__DNE__={scie.env.__DNE2__=42}}")
                .unwrap()
        );
    }

    #[test]
    fn prepare_process_use_cmd_env() {
        let jump = Jump {
            size: 42,
            version: Version::new(0, 1, 0),
            hash: None,
        };
        let lift = Lift {
            name: "test".to_string(),
            description: None,
            base: Some("/tmp/nce".to_string()),
            load_dotenv: true,
            boot: Boot {
                commands: vec![(
                    "".to_owned(),
                    Cmd {
                        env: vec![
                            (
                                config::EnvVar::Replace("SUB_SELECT-v1".to_owned()),
                                Some("v1/exe".to_owned()),
                            ),
                            (
                                config::EnvVar::Replace("SUB_SELECT-v2".to_owned()),
                                Some("v2/binary".to_owned()),
                            ),
                        ]
                        .into_iter()
                        .collect::<IndexMap<_, _>>(),
                        exe: "{scie.files.dist-{scie.env.SELECT=v1}}/\
                            {scie.env.SUB_SELECT-{scie.env.SELECT=v2}}"
                            .to_string(),
                        args: vec![],
                        description: None,
                    },
                )]
                .into_iter()
                .collect::<IndexMap<_, _>>(),
                bindings: Default::default(),
            },
            files: vec![
                File {
                    name: "dist-v1".to_string(),
                    key: None,
                    size: 37,
                    hash: "def".to_string(),
                    file_type: FileType::Archive(ArchiveType::CompressedTar(Compression::Zstd)),
                    executable: None,
                    eager_extract: false,
                    source: Source::Scie,
                },
                File {
                    name: "dist-v2".to_string(),
                    key: None,
                    size: 42,
                    hash: "ghi".to_string(),
                    file_type: FileType::Archive(ArchiveType::Zip),
                    executable: None,
                    eager_extract: false,
                    source: Source::Scie,
                },
            ],
            other: None,
        };

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        let mut file_source = FileSource::Scie(Scie::new(&current_exe.exe, &jump).unwrap());
        let mut context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            IndexMap::new(),
        )
        .unwrap();

        let cmd = lift.boot.commands.get("").unwrap();

        let process = context.prepare_process(cmd).unwrap();
        assert_eq!(
            Process {
                ambient_env: vec![],
                env: process::EnvVars {
                    vars: vec![
                        process::EnvVar::Replace(("SUB_SELECT-v1".into(), "v1/exe".into())),
                        process::EnvVar::Replace(("SUB_SELECT-v2".into(), "v2/binary".into())),
                    ],
                },
                exe: PathBuf::from("/tmp/nce")
                    .join("def")
                    .join("dist-v1/v2/binary")
                    .into(),
                args: vec![],
            },
            process
        );

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            [("SELECT".into(), "v1".into())].into(),
        )
        .unwrap();
        let process = context.prepare_process(cmd).unwrap();
        assert_eq!(
            Process {
                ambient_env: vec![("SELECT".into(), "v1".into())],
                env: process::EnvVars {
                    vars: vec![
                        process::EnvVar::Replace(("SUB_SELECT-v1".into(), "v1/exe".into())),
                        process::EnvVar::Replace(("SUB_SELECT-v2".into(), "v2/binary".into())),
                    ],
                },
                exe: PathBuf::from("/tmp/nce")
                    .join("def")
                    .join("dist-v1/v1/exe")
                    .into(),
                args: vec![],
            },
            process
        );

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            [("SELECT".into(), "v2".into())].into(),
        )
        .unwrap();
        let process = context.prepare_process(cmd).unwrap();
        assert_eq!(
            Process {
                ambient_env: vec![("SELECT".into(), "v2".into())],
                env: process::EnvVars {
                    vars: vec![
                        process::EnvVar::Replace(("SUB_SELECT-v1".into(), "v1/exe".into())),
                        process::EnvVar::Replace(("SUB_SELECT-v2".into(), "v2/binary".into())),
                    ],
                },
                exe: PathBuf::from("/tmp/nce")
                    .join("ghi")
                    .join("dist-v2/v2/binary")
                    .into(),
                args: vec![],
            },
            process
        );
    }

    #[test]
    fn prepare_process_use_cmd_env_recursive() {
        let jump = Jump {
            size: 42,
            version: Version::new(0, 1, 0),
            hash: None,
        };
        let lift = Lift {
            name: "test".to_string(),
            description: None,
            base: Some("/tmp/nce".to_string()),
            load_dotenv: true,
            boot: Boot {
                commands: vec![(
                    "".to_owned(),
                    Cmd {
                        env: vec![
                            (
                                config::EnvVar::Replace("A".to_owned()),
                                Some("{scie.env.B}".to_owned()),
                            ),
                            (
                                config::EnvVar::Replace("B".to_owned()),
                                Some("{scie.env.C}".to_owned()),
                            ),
                            (
                                config::EnvVar::Replace("C".to_owned()),
                                Some("{scie.env.D=c}".to_owned()),
                            ),
                            (
                                config::EnvVar::Replace("PATH".to_owned()),
                                Some("{scie.env.A}:{scie.env.E=e}:{scie.env.F}".to_owned()),
                            ),
                            (
                                config::EnvVar::Replace("F".to_owned()),
                                Some("{scie.env.PATH}".to_owned()),
                            ),
                        ]
                        .into_iter()
                        .collect::<IndexMap<_, _>>(),
                        exe: "{scie.env.A}".to_string(),
                        args: vec![],
                        description: None,
                    },
                )]
                .into_iter()
                .collect::<IndexMap<_, _>>(),
                bindings: Default::default(),
            },
            files: vec![],
            other: None,
        };

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        let mut file_source = FileSource::Scie(Scie::new(&current_exe.exe, &jump).unwrap());
        let mut context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            [("PATH".into(), "/test/path".into())].into(),
        )
        .unwrap();

        let cmd = lift.boot.commands.get("").unwrap();

        let process = context.prepare_process(cmd).unwrap();
        let reified_path = "c:e:/test/path";
        assert_eq!(
            Process {
                ambient_env: vec![("PATH".into(), "/test/path".into())],
                env: process::EnvVars {
                    vars: vec![
                        process::EnvVar::Replace(("A".into(), "c".into())),
                        process::EnvVar::Replace(("B".into(), "c".into())),
                        process::EnvVar::Replace(("C".into(), "c".into())),
                        process::EnvVar::Replace(("PATH".into(), reified_path.into())),
                        process::EnvVar::Replace(("F".into(), reified_path.into())),
                    ]
                },
                exe: "c".into(),
                args: vec![],
            },
            process
        );

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe::from_path(scie.path());
        context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            [
                ("D".into(), "d".into()),
                ("PATH".into(), "/test/path".into()),
            ]
            .into(),
        )
        .unwrap();
        let process = context.prepare_process(cmd).unwrap();
        let reified_path = "d:e:/test/path";
        assert_eq!(
            Process {
                ambient_env: vec![
                    ("D".into(), "d".into()),
                    ("PATH".into(), "/test/path".into())
                ],
                env: process::EnvVars {
                    vars: vec![
                        process::EnvVar::Replace(("A".into(), "d".into())),
                        process::EnvVar::Replace(("B".into(), "d".into())),
                        process::EnvVar::Replace(("C".into(), "d".into())),
                        process::EnvVar::Replace(("PATH".into(), reified_path.into())),
                        process::EnvVar::Replace(("F".into(), reified_path.into())),
                    ]
                },
                exe: "d".into(),
                args: vec![],
            },
            process
        );
    }

    #[test]
    fn prepare_process_use_scie_and_scie_argv0() {
        let jump = Jump {
            size: 42,
            version: Version::new(0, 1, 0),
            hash: None,
        };
        let lift = Lift {
            name: "test".into(),
            description: None,
            base: Some("/tmp/nce".into()),
            load_dotenv: true,
            boot: Boot {
                commands: vec![(
                    "".to_owned(),
                    Cmd {
                        env: IndexMap::new(),
                        exe: "{scie}".into(),
                        args: vec![
                            "{scie.env.SCIE_ARGV0}".into(),
                            "{scie.argv0}".into(),
                            "{scie.env.SCIE}".into(),
                        ],
                        description: None,
                    },
                )]
                .into_iter()
                .collect::<IndexMap<_, _>>(),
                bindings: Default::default(),
            },
            files: vec![],
            other: None,
        };

        let scie = tempfile::Builder::new()
            .prefix("scie.")
            .suffix(".exe")
            .tempfile()
            .unwrap();
        let current_exe = CurrentExe {
            exe: scie.path().to_path_buf(),
            invoked_as: "invoked_as".into(),
        };
        let mut file_source = FileSource::Scie(Scie::new(&current_exe.exe, &jump).unwrap());
        let mut context = Context::new(
            &current_exe,
            &jump,
            &lift,
            &mut file_source,
            [
                ("SCIE".into(), scie.path().into()),
                ("SCIE_ARGV0".into(), "invoked_as".into()),
            ]
            .into(),
        )
        .unwrap();

        let cmd = lift.boot.commands.get("").unwrap();
        let process = context.prepare_process(cmd).unwrap();
        assert_eq!(
            Process {
                ambient_env: vec![
                    ("SCIE".into(), scie.path().into()),
                    ("SCIE_ARGV0".into(), "invoked_as".into())
                ],
                env: process::EnvVars { vars: vec![] },
                exe: scie.path().into(),
                args: vec!["invoked_as".into(), "invoked_as".into(), scie.path().into()],
            },
            process
        );
    }
}
