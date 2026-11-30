use anyhow::{Context, Result, bail};
use inquire::Select;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::{ArgDef, GrimoireConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub enum ProcessEvent {
    Started {
        sigil: String,
        cmd: String,
    },
    Line {
        sigil: String,
        stream: ProcessStream,
        text: String,
    },
    Finished {
        sigil: String,
        success: bool,
        status: String,
    },
}

#[derive(Clone)]
pub enum OutputMode {
    Inherit,
    Capture(mpsc::UnboundedSender<ProcessEvent>),
}

#[derive(Clone, Debug)]
pub struct CancelToken {
    rx: tokio::sync::watch::Receiver<bool>,
}

impl CancelToken {
    pub fn new() -> (Self, tokio::sync::watch::Sender<bool>) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (Self { rx }, tx)
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        loop {
            if self.rx.changed().await.is_err() {
                if *self.rx.borrow() {
                    return;
                }
                std::future::pending::<()>().await;
            }
            if *self.rx.borrow() {
                return;
            }
        }
    }
}

fn detect_language_from_file(path: &Path) -> Option<String> {
    if let Ok(file) = std::fs::File::open(path) {
        let mut reader = BufReader::new(file);
        let mut first_line = String::new();

        if reader.read_line(&mut first_line).is_ok() && first_line.starts_with("#!") {
            let parts: Vec<&str> = first_line[2..].split_whitespace().collect();
            if let Some(last) = parts.last() {
                let interpreter = last.split('/').next_back().unwrap_or("");
                if !interpreter.is_empty() {
                    return Some(interpreter.to_string());
                }
            }
        }
    }
    None
}

pub fn init_grimoire() -> Result<()> {
    let path = Path::new("Grimoire.toml");

    if path.exists() {
        bail!("A Grimoire.toml already exists");
    }

    let template = r#"version = "1"

[sigil.hello]
description = "A Simple Welcome spell"
language = "shell"
run = "echo 'Welcome to Grimoire!'"
    "#;

    fs::write(path, template).context("Failed to write the new Grimoire.toml file")?;

    println!("Grimoire.toml created. Try running it with 'grim cast hello'");

    Ok(())
}

pub fn list_sigils(config: &GrimoireConfig) {
    println!("Available Sigils in Grimoire v{}:\n", config.version);
    for (name, sigil) in &config.sigils {
        let desc = sigil.description.as_deref().unwrap_or("No description");
        println!("    {name:<15} - {desc}");
    }
}

pub async fn cast_sigil(
    config: &GrimoireConfig,
    name: &str,
    extra_args: Vec<String>,
) -> Result<()> {
    let (cancel, _tx) = CancelToken::new();
    execute_inner(
        config,
        name,
        Vec::new(),
        extra_args,
        &OutputMode::Inherit,
        None,
        &cancel,
    )
    .await
}

pub async fn cast_sigil_captured(
    config: &GrimoireConfig,
    name: &str,
    extra_args: Vec<String>,
    tx: mpsc::UnboundedSender<ProcessEvent>,
    pre_resolved: Option<&HashMap<String, HashMap<String, String>>>,
    cancel: CancelToken,
) -> Result<()> {
    execute_inner(
        config,
        name,
        Vec::new(),
        extra_args,
        &OutputMode::Capture(tx),
        pre_resolved,
        &cancel,
    )
    .await
}

pub fn collect_sigil_args(
    config: &GrimoireConfig,
    name: &str,
    path: &mut Vec<String>,
    out: &mut HashMap<String, HashMap<String, String>>,
) -> Result<()> {
    if path.contains(&name.to_string()) {
        bail!("Cyclic dependency detected! Spell fizzled at: {:?}", path);
    }

    let sigil = config
        .sigils
        .get(name)
        .with_context(|| format!("Sigil '{}' not found in the spellbook.", name))?;

    path.push(name.to_string());

    for dep in &sigil.depends {
        collect_sigil_args(config, dep, path, out)?;
    }

    path.pop();

    if out.contains_key(name) {
        return Ok(());
    }

    let mut resolved_args = HashMap::new();
    for (arg_name, arg_def) in &sigil.args {
        match arg_def {
            ArgDef::Simple(val) => {
                resolved_args.insert(arg_name.clone(), val.clone());
            }
            ArgDef::Detailed {
                kind,
                choices,
                default,
            } => {
                if kind == "select" {
                    if let Some(options) = choices {
                        let prompt_msg = format!("Select {} for '{}':", arg_name, name);
                        let mut select = Select::new(&prompt_msg, options.clone());

                        if let Some(def_val) = default
                            && let Some(idx) = options.iter().position(|x| x == def_val)
                        {
                            select = select.with_starting_cursor(idx);
                        }

                        let selection = select.prompt()?;
                        resolved_args.insert(arg_name.clone(), selection);
                    } else if let Some(def_val) = default {
                        resolved_args.insert(arg_name.clone(), def_val.clone());
                    }
                } else if let Some(def_val) = default {
                    resolved_args.insert(arg_name.clone(), def_val.clone());
                }
            }
        }
    }

    out.insert(name.to_string(), resolved_args);
    Ok(())
}

fn resolve_args_for_sigil(
    sigil_args: &indexmap::IndexMap<String, ArgDef>,
    pre_resolved: Option<&HashMap<String, HashMap<String, String>>>,
    sigil_name: &str,
) -> Result<HashMap<String, String>> {
    if let Some(all) = pre_resolved {
        if let Some(resolved) = all.get(sigil_name) {
            return Ok(resolved.clone());
        }
        // If pre-resolved map exists but sigil missing, fall back to defaults/simple only.
        let mut resolved_args = HashMap::new();
        for (arg_name, arg_def) in sigil_args {
            match arg_def {
                ArgDef::Simple(val) => {
                    resolved_args.insert(arg_name.clone(), val.clone());
                }
                ArgDef::Detailed { default, .. } => {
                    if let Some(def_val) = default {
                        resolved_args.insert(arg_name.clone(), def_val.clone());
                    }
                }
            }
        }
        return Ok(resolved_args);
    }

    let mut resolved_args = HashMap::new();
    for (arg_name, arg_def) in sigil_args {
        match arg_def {
            ArgDef::Simple(val) => {
                resolved_args.insert(arg_name.clone(), val.clone());
            }
            ArgDef::Detailed {
                kind,
                choices,
                default,
            } => {
                if kind == "select" {
                    if let Some(options) = choices {
                        let prompt_msg = format!("Select {}:", arg_name);
                        let mut select = Select::new(&prompt_msg, options.clone());

                        if let Some(def_val) = default
                            && let Some(idx) = options.iter().position(|x| x == def_val)
                        {
                            select = select.with_starting_cursor(idx);
                        }

                        let selection = select.prompt()?;
                        resolved_args.insert(arg_name.clone(), selection);
                    } else if let Some(def_val) = default {
                        resolved_args.insert(arg_name.clone(), def_val.clone());
                    }
                } else if let Some(def_val) = default {
                    resolved_args.insert(arg_name.clone(), def_val.clone());
                }
            }
        }
    }
    Ok(resolved_args)
}

async fn emit_line(output: &OutputMode, sigil: &str, stream: ProcessStream, text: String) {
    match output {
        OutputMode::Inherit => match stream {
            ProcessStream::Stdout => {
                println!("{}", text);
            }
            ProcessStream::Stderr => {
                eprintln!("{}", text);
            }
        },
        OutputMode::Capture(tx) => {
            let _ = tx.send(ProcessEvent::Line {
                sigil: sigil.to_string(),
                stream,
                text,
            });
        }
    }
}

fn emit_started(output: &OutputMode, sigil: &str, cmd: &str) {
    if let OutputMode::Capture(tx) = output {
        let _ = tx.send(ProcessEvent::Started {
            sigil: sigil.to_string(),
            cmd: cmd.to_string(),
        });
    }
}

fn emit_finished(output: &OutputMode, sigil: &str, success: bool, status: String) {
    if let OutputMode::Capture(tx) = output {
        let _ = tx.send(ProcessEvent::Finished {
            sigil: sigil.to_string(),
            success,
            status,
        });
    }
}

async fn pipe_reader(
    reader: impl tokio::io::AsyncRead + Unpin,
    sigil: String,
    stream: ProcessStream,
    tx: mpsc::UnboundedSender<ProcessEvent>,
) {
    let mut lines = TokioBufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let _ = tx.send(ProcessEvent::Line {
            sigil: sigil.clone(),
            stream,
            text: line,
        });
    }
}

fn execute_inner<'a>(
    config: &'a GrimoireConfig,
    name: &'a str,
    path: Vec<String>,
    extra_args: Vec<String>,
    output: &'a OutputMode,
    pre_resolved: Option<&'a HashMap<String, HashMap<String, String>>>,
    cancel: &'a CancelToken,
) -> Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if cancel.is_cancelled() {
            emit_finished(output, name, false, "cancelled".to_string());
            bail!("Spell cancelled: Sigil '{}' was cancelled", name);
        }

        if path.contains(&name.to_string()) {
            bail!("Cyclic dependency detected! Spell fizzled at: {:?}", path);
        }

        let sigil = config
            .sigils
            .get(name)
            .with_context(|| format!("Sigil '{}' not found in the spellbook.", name))?;

        let mut current_path = path.clone();
        current_path.push(name.to_string());

        for dep in &sigil.depends {
            execute_inner(
                config,
                dep,
                current_path.clone(),
                Vec::new(),
                output,
                pre_resolved,
                cancel,
            )
            .await?;
        }

        if cancel.is_cancelled() {
            emit_finished(output, name, false, "cancelled".to_string());
            bail!("Spell cancelled: Sigil '{}' was cancelled", name);
        }

        let resolved_args = resolve_args_for_sigil(&sigil.args, pre_resolved, name)?;

        let mut final_run_cmd = sigil.run.clone();
        let mut merged_args = HashMap::new();

        for (key, val) in &config.ingredients {
            merged_args.insert(key.clone(), val.clone());
        }

        for (key, val) in resolved_args {
            merged_args.insert(key, val);
        }

        for (key, val) in merged_args {
            let template_key = format!("{{{{{}}}}}", key);
            final_run_cmd = final_run_cmd.replace(&template_key, &val);
        }

        if !sigil.silent {
            match output {
                OutputMode::Inherit => {
                    println!("> Executing [{}]: {}", name, final_run_cmd);
                }
                OutputMode::Capture(_) => {
                    emit_line(
                        output,
                        name,
                        ProcessStream::Stdout,
                        format!("> Executing [{}]: {}", name, final_run_cmd),
                    )
                    .await;
                }
            }
        }
        emit_started(output, name, &final_run_cmd);

        let path = Path::new(&final_run_cmd);
        let is_file = path.is_file();

        let mut lang_opt = sigil.language.clone();

        if is_file && lang_opt.is_none() && cfg!(target_os = "windows") {
            lang_opt = detect_language_from_file(path);
        }

        let lang = lang_opt.as_deref().unwrap_or("shell");
        let trailing = extra_args.join(" ");

        let mut temp_files_to_cleanup = Vec::new();

        let mut cmd = match lang {
            "python" | "python3" => {
                let mut c = Command::new("python3");
                if is_file {
                    c.arg(&final_run_cmd).args(&extra_args);
                } else {
                    c.arg("-c").arg(&final_run_cmd).args(&extra_args);
                }
                c
            }
            "javascript" | "node" => {
                let mut c = Command::new("node");
                if is_file {
                    c.arg(&final_run_cmd).args(&extra_args);
                } else {
                    c.arg("-e").arg(&final_run_cmd).args(&extra_args);
                }
                c
            }
            "c" => {
                let src = if is_file {
                    final_run_cmd.clone()
                } else {
                    ".grimoire_tmp.c".to_string()
                };
                let exe = if cfg!(target_os = "windows") {
                    ".grimoire_tmp.exe"
                } else {
                    ".grimoire_tmp"
                };
                let exe_run = if cfg!(target_os = "windows") {
                    ".\\.grimoire_tmp.exe"
                } else {
                    "./.grimoire_tmp"
                };

                if !is_file {
                    std::fs::write(&src, &final_run_cmd)
                        .expect("Failed to scribe temporary C file");
                    temp_files_to_cleanup.push(src.clone());
                }

                temp_files_to_cleanup.push(exe.to_string());

                let mut compile = Command::new("gcc");
                compile.args([&src, "-o", exe]);
                if matches!(output, OutputMode::Capture(_)) {
                    compile.stdout(Stdio::piped()).stderr(Stdio::piped());
                }
                let mut compile_child = compile
                    .spawn()
                    .context("Failed to execute gcc. Is it installed?")?;
                if let OutputMode::Capture(tx) = output {
                    let mut readers = Vec::new();
                    if let Some(stdout) = compile_child.stdout.take() {
                        readers.push(tokio::spawn(pipe_reader(
                            stdout,
                            name.to_string(),
                            ProcessStream::Stdout,
                            tx.clone(),
                        )));
                    }
                    if let Some(stderr) = compile_child.stderr.take() {
                        readers.push(tokio::spawn(pipe_reader(
                            stderr,
                            name.to_string(),
                            ProcessStream::Stderr,
                            tx.clone(),
                        )));
                    }
                    let mut cancel_rx = cancel.clone();
                    let compile_status = tokio::select! {
                        res = compile_child.wait() => res?,
                        _ = cancel_rx.cancelled() => {
                            let _ = compile_child.kill().await;
                            let _ = compile_child.wait().await;
                            for r in readers {
                                let _ = r.await;
                            }
                            cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                            emit_finished(output, name, false, "cancelled".to_string());
                            bail!("Spell cancelled: Sigil '{}' was cancelled during C compilation", name);
                        }
                    };
                    for r in readers {
                        let _ = r.await;
                    }
                    if !compile_status.success() {
                        cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                        emit_finished(output, name, false, compile_status.to_string());
                        bail!("C compilation failed for sigil '{}'", name);
                    }
                } else {
                    let mut cancel_rx = cancel.clone();
                    let compile_status = tokio::select! {
                        res = compile_child.wait() => res?,
                        _ = cancel_rx.cancelled() => {
                            let _ = compile_child.kill().await;
                            let _ = compile_child.wait().await;
                            cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                            emit_finished(output, name, false, "cancelled".to_string());
                            bail!("Spell cancelled: Sigil '{}' was cancelled during C compilation", name);
                        }
                    };
                    if !compile_status.success() {
                        cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                        bail!("C compilation failed for sigil '{}'", name);
                    }
                }

                let mut c = Command::new(exe_run);
                c.args(&extra_args);
                c
            }
            "cpp" | "c++" => {
                let src = if is_file {
                    final_run_cmd.clone()
                } else {
                    ".grimoire_tmp.cpp".to_string()
                };
                let exe = if cfg!(target_os = "windows") {
                    ".grimoire_tmp.exe"
                } else {
                    ".grimoire_tmp"
                };
                let exe_run = if cfg!(target_os = "windows") {
                    ".\\.grimoire_tmp.exe"
                } else {
                    "./.grimoire_tmp"
                };

                if !is_file {
                    std::fs::write(&src, &final_run_cmd)
                        .expect("Failed to scribe temporary C++ file");
                    temp_files_to_cleanup.push(src.clone());
                }

                temp_files_to_cleanup.push(exe.to_string());

                let mut compile = Command::new("g++");
                compile.args([&src, "-o", exe]);
                if matches!(output, OutputMode::Capture(_)) {
                    compile.stdout(Stdio::piped()).stderr(Stdio::piped());
                }
                let mut compile_child = compile
                    .spawn()
                    .context("Failed to execute g++. Is it installed?")?;
                if let OutputMode::Capture(tx) = output {
                    let mut readers = Vec::new();
                    if let Some(stdout) = compile_child.stdout.take() {
                        readers.push(tokio::spawn(pipe_reader(
                            stdout,
                            name.to_string(),
                            ProcessStream::Stdout,
                            tx.clone(),
                        )));
                    }
                    if let Some(stderr) = compile_child.stderr.take() {
                        readers.push(tokio::spawn(pipe_reader(
                            stderr,
                            name.to_string(),
                            ProcessStream::Stderr,
                            tx.clone(),
                        )));
                    }
                    let mut cancel_rx = cancel.clone();
                    let compile_status = tokio::select! {
                        res = compile_child.wait() => res?,
                        _ = cancel_rx.cancelled() => {
                            let _ = compile_child.kill().await;
                            let _ = compile_child.wait().await;
                            for r in readers {
                                let _ = r.await;
                            }
                            cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                            emit_finished(output, name, false, "cancelled".to_string());
                            bail!("Spell cancelled: Sigil '{}' was cancelled during C++ compilation", name);
                        }
                    };
                    for r in readers {
                        let _ = r.await;
                    }
                    if !compile_status.success() {
                        cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                        emit_finished(output, name, false, compile_status.to_string());
                        bail!("C++ compilation failed for sigil '{}'", name);
                    }
                } else {
                    let mut cancel_rx = cancel.clone();
                    let compile_status = tokio::select! {
                        res = compile_child.wait() => res?,
                        _ = cancel_rx.cancelled() => {
                            let _ = compile_child.kill().await;
                            let _ = compile_child.wait().await;
                            cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                            emit_finished(output, name, false, "cancelled".to_string());
                            bail!("Spell cancelled: Sigil '{}' was cancelled during C++ compilation", name);
                        }
                    };
                    if !compile_status.success() {
                        cleanup_temp_files(&temp_files_to_cleanup, &src, is_file, exe);
                        bail!("C++ compilation failed for sigil '{}'", name);
                    }
                }

                let mut c = Command::new(exe_run);
                c.args(&extra_args);
                c
            }
            "bash" => {
                let mut c = Command::new("bash");
                if is_file {
                    c.arg(&final_run_cmd).args(&extra_args);
                } else {
                    let run_str = if trailing.is_empty() {
                        final_run_cmd.clone()
                    } else {
                        format!("{} {}", final_run_cmd, trailing)
                    };
                    c.arg("-c").arg(&run_str);
                }
                c
            }
            "zsh" => {
                let mut c = Command::new("zsh");
                if is_file {
                    c.arg(&final_run_cmd).args(&extra_args);
                } else {
                    let run_str = if trailing.is_empty() {
                        final_run_cmd.clone()
                    } else {
                        format!("{} {}", final_run_cmd, trailing)
                    };
                    c.arg("-c").arg(&run_str);
                }
                c
            }
            "powershell" | "pwsh" => {
                let mut c = Command::new("pwsh");
                if is_file {
                    c.arg("-File").arg(&final_run_cmd).args(&extra_args);
                } else {
                    let run_str = if trailing.is_empty() {
                        final_run_cmd.clone()
                    } else {
                        format!("{} {}", final_run_cmd, trailing)
                    };
                    c.arg("-Command").arg(&run_str);
                }
                c
            }
            _ => {
                if is_file {
                    let mut c = Command::new(&final_run_cmd);
                    c.args(&extra_args);
                    c
                } else {
                    let run_str = if trailing.is_empty() {
                        final_run_cmd.clone()
                    } else {
                        format!("{} {}", final_run_cmd, trailing)
                    };

                    if cfg!(target_os = "windows") {
                        let mut c = Command::new("cmd");
                        c.args(["/C", &run_str]);
                        c
                    } else {
                        let mut c = Command::new("sh");
                        c.arg("-c").arg(&run_str);
                        c
                    }
                }
            }
        };

        if matches!(output, OutputMode::Capture(_)) {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                emit_finished(output, name, false, "permission denied".to_string());
                bail!(
                    "Spell failed: Permission denied while starting '{}'. Check execute permissions for the target file or interpreter.",
                    final_run_cmd
                );
            }
            Err(e) => {
                emit_finished(output, name, false, "spawn failed".to_string());
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to spawn interpreter for language '{}'",
                    lang
                )));
            }
        };

        let status = if let OutputMode::Capture(tx) = output {
            let mut readers = Vec::new();
            if let Some(stdout) = child.stdout.take() {
                readers.push(tokio::spawn(pipe_reader(
                    stdout,
                    name.to_string(),
                    ProcessStream::Stdout,
                    tx.clone(),
                )));
            }
            if let Some(stderr) = child.stderr.take() {
                readers.push(tokio::spawn(pipe_reader(
                    stderr,
                    name.to_string(),
                    ProcessStream::Stderr,
                    tx.clone(),
                )));
            }
            let mut cancel_rx = cancel.clone();
            let status = tokio::select! {
                res = child.wait() => res?,
                _ = cancel_rx.cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await?;
                    for r in readers {
                        let _ = r.await;
                    }
                    for file in &temp_files_to_cleanup {
                        std::fs::remove_file(file).ok();
                    }
                    emit_finished(output, name, false, "cancelled".to_string());
                    bail!("Spell cancelled: Sigil '{}' was cancelled", name);
                }
            };
            for r in readers {
                let _ = r.await;
            }
            status
        } else {
            let mut cancel_rx = cancel.clone();
            tokio::select! {
                res = child.wait() => res?,
                _ = cancel_rx.cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    for file in &temp_files_to_cleanup {
                        std::fs::remove_file(file).ok();
                    }
                    emit_finished(output, name, false, "cancelled".to_string());
                    bail!("Spell cancelled: Sigil '{}' was cancelled", name);
                }
            }
        };

        for file in temp_files_to_cleanup {
            std::fs::remove_file(file).ok();
        }

        if !status.success() {
            emit_finished(output, name, false, status.to_string());
            bail!("Spell failed: Sigil '{}' exited with {}", name, status);
        }

        emit_finished(output, name, true, status.to_string());
        Ok(())
    })
}

fn cleanup_temp_files(temp_files_to_cleanup: &[String], src: &str, is_file: bool, exe: &str) {
    if !is_file {
        std::fs::remove_file(src).ok();
    }
    std::fs::remove_file(exe).ok();
    // also remove any tracked temp files if present
    for file in temp_files_to_cleanup {
        std::fs::remove_file(file).ok();
    }
}

pub fn list_languages() {
    println!("Known Tongues (Supported Languages) in Grimoire:\n");

    println!("  {:<15} - Default system shell (Fallback)", "shell");
    println!("  {:<15} - Bourne Again SHell", "bash");
    println!("  {:<15} - Z Shell", "zsh");
    println!("  {:<15} - PowerShell (pwsh / powershell)", "powershell");
    println!("  {:<15} - Python 3 (python / python3)", "python");
    println!("  {:<15} - Node.js (javascript / node)", "javascript");
    println!("  {:<15} - C (compiled via gcc)", "c");
    println!("  {:<15} - C++ (compiled via g++)", "cpp");

    println!("\nNote: If your run command points to a file (e.g., 'scripts/spell.py'),");
    println!("Grimoire can auto-detect the tongue natively using the file's shebang!");
}
