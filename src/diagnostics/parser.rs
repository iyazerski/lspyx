use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use url::Url;

use super::{
    DiagnosticFix, DiagnosticPosition, DiagnosticRecord, DiagnosticSource, compact_message,
};

#[derive(Debug, Deserialize)]
struct RuffDiagnostic {
    code: Option<String>,
    filename: PathBuf,
    location: RuffPosition,
    end_location: RuffPosition,
    message: String,
    severity: Option<String>,
    fix: Option<RuffFix>,
}

#[derive(Debug, Deserialize)]
struct RuffPosition {
    row: usize,
    column: usize,
}

#[derive(Debug, Deserialize)]
struct RuffFix {
    applicability: Option<String>,
    message: Option<String>,
}

pub(super) fn parse_ruff_output(
    bytes: &[u8],
    workspace_root: &Path,
) -> Result<Vec<DiagnosticRecord>> {
    let diagnostics: Vec<RuffDiagnostic> =
        serde_json::from_slice(bytes).context("ruff returned invalid JSON diagnostics")?;

    Ok(diagnostics
        .into_iter()
        .map(|diagnostic| DiagnosticRecord {
            source: DiagnosticSource::Ruff,
            code: diagnostic.code.unwrap_or_else(|| "unknown".to_string()),
            severity: diagnostic.severity,
            message: compact_message(&diagnostic.message),
            file: absolute_diagnostic_path(workspace_root, &diagnostic.filename),
            start: DiagnosticPosition {
                line: diagnostic.location.row,
                column: diagnostic.location.column,
            },
            end: DiagnosticPosition {
                line: diagnostic.end_location.row,
                column: diagnostic.end_location.column,
            },
            fix: diagnostic.fix.map(|fix| DiagnosticFix {
                applicability: fix.applicability,
                message: fix.message,
            }),
        })
        .collect())
}

#[derive(Debug, Deserialize)]
struct SarifReport {
    #[serde(default)]
    runs: Vec<SarifRun>,
}

#[derive(Debug, Deserialize)]
struct SarifRun {
    #[serde(default)]
    results: Vec<SarifResult>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult {
    rule_id: Option<String>,
    level: Option<String>,
    message: SarifMessage,
    #[serde(default)]
    locations: Vec<SarifLocation>,
    #[serde(default)]
    fixes: Vec<SarifFix>,
}

#[derive(Debug, Deserialize)]
struct SarifMessage {
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SarifLocation {
    physical_location: Option<SarifPhysicalLocation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SarifPhysicalLocation {
    artifact_location: Option<SarifArtifactLocation>,
    region: Option<SarifRegion>,
}

#[derive(Debug, Deserialize)]
struct SarifArtifactLocation {
    uri: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SarifRegion {
    start_line: usize,
    start_column: Option<usize>,
    end_line: Option<usize>,
    end_column: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct SarifFix {
    description: Option<SarifMessage>,
}

pub(super) fn parse_ty_output(
    bytes: &[u8],
    workspace_root: &Path,
) -> Result<Vec<DiagnosticRecord>> {
    let report: SarifReport =
        serde_json::from_slice(bytes).context("ty returned invalid SARIF diagnostics")?;

    report
        .runs
        .into_iter()
        .flat_map(|run| run.results)
        .map(|result| {
            let physical = result
                .locations
                .first()
                .and_then(|location| location.physical_location.as_ref());
            let file = match physical.and_then(|location| location.artifact_location.as_ref()) {
                Some(artifact) => sarif_artifact_path(workspace_root, &artifact.uri)?,
                None => workspace_root.to_path_buf(),
            };
            let (start, end) = sarif_range(physical.and_then(|location| location.region.as_ref()));
            let fix = result.fixes.into_iter().next().map(|fix| DiagnosticFix {
                applicability: None,
                message: fix
                    .description
                    .map(|description| compact_message(&description.text)),
            });

            Ok(DiagnosticRecord {
                source: DiagnosticSource::Ty,
                code: result.rule_id.unwrap_or_else(|| "unknown".to_string()),
                severity: result.level,
                message: compact_message(&result.message.text),
                file,
                start,
                end,
                fix,
            })
        })
        .collect()
}

fn sarif_range(region: Option<&SarifRegion>) -> (DiagnosticPosition, DiagnosticPosition) {
    let Some(region) = region else {
        let start = DiagnosticPosition { line: 1, column: 1 };
        return (start, start);
    };
    let start = DiagnosticPosition {
        line: region.start_line,
        column: region.start_column.unwrap_or(1),
    };
    let end = DiagnosticPosition {
        line: region.end_line.unwrap_or(start.line),
        column: region.end_column.unwrap_or(start.column),
    };
    (start, end)
}

fn sarif_artifact_path(workspace_root: &Path, uri: &str) -> Result<PathBuf> {
    if uri.starts_with("file://") {
        Url::parse(uri)
            .with_context(|| format!("failed to parse SARIF URI {uri}"))?
            .to_file_path()
            .map_err(|()| anyhow!("failed to convert SARIF URI {uri} to path"))
    } else {
        Ok(absolute_diagnostic_path(workspace_root, Path::new(uri)))
    }
}

fn absolute_diagnostic_path(workspace_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    }
}
