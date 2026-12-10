//! `archee outpost install` and `archee outpost doctor`: idempotent toolchain setup and checks.

use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::cli::Cli;
use crate::output::{CliError, EXIT_ERROR, ReportStatus, emit_report};
use crate::platform;

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);

const TOOL_CLI: &str = "agentcad";
const TOOL_PYTHON: &str = "agentcad-python";
const TOOL_VCS: &str = "jj";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckStatus {
    Ok,
    Missing,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ToolCheck {
    pub(crate) name: String,
    pub(crate) status: CheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DoctorReport {
    pub(crate) ok: bool,
    pub(crate) os: String,
    pub(crate) checks: Vec<ToolCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstallStatus {
    Present,
    Installed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstallStep {
    pub(crate) name: String,
    pub(crate) status: InstallStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstallReport {
    pub(crate) ok: bool,
    pub(crate) os: String,
    pub(crate) steps: Vec<InstallStep>,
    pub(crate) doctor: DoctorReport,
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| {
            platform::program_files(program)
                .iter()
                .any(|name| directory.join(name).is_file())
        })
    })
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

async fn run_probe(program: &str, args: &[&str]) -> Result<String, (CheckStatus, String)> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                (CheckStatus::Missing, format!("{program} not found on PATH"))
            } else {
                (
                    CheckStatus::Error,
                    format!("could not run {program}: {error}"),
                )
            }
        })?;
    let output = tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_elapsed| {
            (
                CheckStatus::Error,
                format!("{program} timed out after {}s", PROBE_TIMEOUT.as_secs()),
            )
        })?
        .map_err(|error| (CheckStatus::Error, format!("{program} failed: {error}")))?;
    if output.status.success() {
        let line = first_line(&output.stdout);
        let fallback = first_line(&output.stderr);
        Ok(if line.is_empty() { fallback } else { line })
    } else {
        let detail = first_line(&output.stderr);
        let detail = if detail.is_empty() {
            format!("{program} exited with {}", output.status)
        } else {
            detail
        };
        Err((CheckStatus::Missing, detail))
    }
}

async fn probe_binary(name: &str, program: &str, args: &[&str]) -> ToolCheck {
    if !on_path(program) {
        return ToolCheck {
            name: name.to_owned(),
            status: CheckStatus::Missing,
            version: None,
            detail: Some(format!("{program} not found on PATH")),
            hint: Some("run `archee outpost install`".to_owned()),
        };
    }
    match run_probe(program, args).await {
        Ok(version) => ToolCheck {
            name: name.to_owned(),
            status: CheckStatus::Ok,
            version: Some(version),
            detail: None,
            hint: None,
        },
        Err((status, detail)) => ToolCheck {
            name: name.to_owned(),
            status,
            version: None,
            detail: Some(detail),
            hint: Some("run `archee outpost install`".to_owned()),
        },
    }
}

fn python_program() -> Option<&'static str> {
    let candidates: &[&str] = if cfg!(windows) {
        &["python", "py"]
    } else {
        &["python3", "python"]
    };
    candidates.iter().copied().find(|name| on_path(name))
}

async fn probe_python_package() -> ToolCheck {
    let Some(python) = python_program() else {
        return ToolCheck {
            name: TOOL_PYTHON.to_owned(),
            status: CheckStatus::Missing,
            version: None,
            detail: Some("python not found on PATH".to_owned()),
            hint: Some("install Python 3.12+ and run `archee outpost install`".to_owned()),
        };
    };
    let script = "import agentcad; print(getattr(agentcad, '__version__', 'installed'))";
    let args: &[&str] = if python == "py" {
        &["-3", "-c", script]
    } else {
        &["-c", script]
    };
    match run_probe(python, args).await {
        Ok(version) => ToolCheck {
            name: TOOL_PYTHON.to_owned(),
            status: CheckStatus::Ok,
            version: Some(version),
            detail: None,
            hint: None,
        },
        Err((status, detail)) => ToolCheck {
            name: TOOL_PYTHON.to_owned(),
            status,
            version: None,
            detail: Some(detail),
            hint: Some("run `archee outpost install`".to_owned()),
        },
    }
}

pub(crate) async fn probe_toolchain() -> DoctorReport {
    let checks = vec![
        probe_binary(TOOL_CLI, "agentcad", &["--version"]).await,
        probe_python_package().await,
        probe_binary(TOOL_VCS, "jj", &["--version"]).await,
    ];
    let ok = checks.iter().all(|check| check.status == CheckStatus::Ok);
    DoctorReport {
        ok,
        os: std::env::consts::OS.to_owned(),
        checks,
    }
}

fn render_doctor(report: &DoctorReport) -> String {
    let mut lines = Vec::with_capacity(report.checks.len() + 2);
    for check in &report.checks {
        let label = match check.status {
            CheckStatus::Ok => "ok     ",
            CheckStatus::Missing => "missing",
            CheckStatus::Error => "error  ",
        };
        let detail = check
            .version
            .as_deref()
            .or(check.detail.as_deref())
            .unwrap_or_default();
        lines.push(format!("{label} {:<16} {detail}", check.name));
    }
    if !report.ok {
        lines.push("next: archee outpost install".to_owned());
    }
    lines.join("\n")
}

pub(crate) async fn doctor(cli: &Cli) -> Result<(), CliError> {
    let report = probe_toolchain().await;
    let text = render_doctor(&report);
    let status = if report.ok {
        ReportStatus::Ok
    } else {
        ReportStatus::Failed
    };
    emit_report(cli.output_format(), status, &report, &text)?;
    if report.ok {
        Ok(())
    } else {
        Err(CliError::silent(EXIT_ERROR))
    }
}

async fn run_install_command(program: &str, args: &[&str]) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not start {program}: {error}"))?;
    match tokio::time::timeout(INSTALL_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{program} exited with {status}")),
        Ok(Err(error)) => Err(format!("{program} failed: {error}")),
        Err(_) => Err(format!(
            "{program} timed out after {}s",
            INSTALL_TIMEOUT.as_secs()
        )),
    }
}

fn plan_install(tool: &str) -> Result<(&'static str, Vec<&'static str>), String> {
    match tool {
        TOOL_CLI => {
            if on_path("uv") {
                Ok(("uv", vec!["tool", "install", "--upgrade", "agentcad"]))
            } else if on_path("cargo") {
                Ok(("cargo", vec!["install", "--locked", "agentcad"]))
            } else if cfg!(windows) {
                Ok((
                    "powershell",
                    vec![
                        "-NoProfile",
                        "-Command",
                        "irm https://archee.studio/install-agentcad.ps1 | iex",
                    ],
                ))
            } else {
                Ok((
                    "sh",
                    vec![
                        "-c",
                        "t=$(mktemp) && curl -fsSL https://archee.studio/install-agentcad.sh -o \"$t\" && sh \"$t\"; s=$?; rm -f \"$t\"; exit $s",
                    ],
                ))
            }
        }
        TOOL_PYTHON => {
            if on_path("uv") {
                Ok(("uv", vec!["pip", "install", "--system", "agentcad"]))
            } else if let Some(python) = python_program() {
                if python == "py" {
                    Ok((
                        "py",
                        vec![
                            "-3",
                            "-m",
                            "pip",
                            "install",
                            "--user",
                            "--upgrade",
                            "agentcad",
                        ],
                    ))
                } else {
                    Ok((
                        python,
                        vec!["-m", "pip", "install", "--user", "--upgrade", "agentcad"],
                    ))
                }
            } else {
                Err("no uv or python found on PATH to install agentcad".to_owned())
            }
        }
        TOOL_VCS => {
            if cfg!(target_os = "macos") && on_path("brew") {
                Ok(("brew", vec!["install", "jj"]))
            } else if cfg!(windows) && on_path("winget") {
                Ok((
                    "winget",
                    vec![
                        "install",
                        "--id=martinvonz.jj",
                        "-e",
                        "--accept-package-agreements",
                        "--accept-source-agreements",
                    ],
                ))
            } else if on_path("cargo") {
                Ok(("cargo", vec!["install", "--locked", "jj-cli"]))
            } else if on_path("brew") {
                Ok(("brew", vec!["install", "jj"]))
            } else {
                Err("no brew, winget, or cargo found on PATH to install jj".to_owned())
            }
        }
        other => Err(format!("unknown toolchain component {other}")),
    }
}

pub(crate) async fn install(cli: &Cli) -> Result<(), CliError> {
    let initial = probe_toolchain().await;
    let mut steps = Vec::with_capacity(initial.checks.len());
    for check in &initial.checks {
        if check.status == CheckStatus::Ok {
            steps.push(InstallStep {
                name: check.name.clone(),
                status: InstallStatus::Present,
                detail: check.version.clone(),
            });
            continue;
        }
        match plan_install(&check.name) {
            Ok((program, args)) => match run_install_command(program, &args).await {
                Ok(()) => steps.push(InstallStep {
                    name: check.name.clone(),
                    status: InstallStatus::Installed,
                    detail: None,
                }),
                Err(detail) => steps.push(InstallStep {
                    name: check.name.clone(),
                    status: InstallStatus::Failed,
                    detail: Some(detail),
                }),
            },
            Err(detail) => steps.push(InstallStep {
                name: check.name.clone(),
                status: InstallStatus::Failed,
                detail: Some(detail),
            }),
        }
    }
    let after = probe_toolchain().await;
    let report = InstallReport {
        ok: after.ok,
        os: after.os.clone(),
        steps,
        doctor: after,
    };
    let mut lines: Vec<String> = report
        .steps
        .iter()
        .map(|step| {
            let label = match step.status {
                InstallStatus::Present => "present  ",
                InstallStatus::Installed => "installed",
                InstallStatus::Failed => "failed   ",
            };
            let detail = step.detail.as_deref().unwrap_or_default();
            format!("{label} {:<16} {detail}", step.name)
        })
        .collect();
    if !report.ok {
        lines.push("next: run `archee outpost doctor` to inspect missing tools".to_owned());
    }
    let status = if report.ok {
        ReportStatus::Ok
    } else {
        ReportStatus::Failed
    };
    emit_report(cli.output_format(), status, &report, &lines.join("\n"))?;
    if report.ok {
        Ok(())
    } else {
        Err(CliError::silent(EXIT_ERROR))
    }
}
