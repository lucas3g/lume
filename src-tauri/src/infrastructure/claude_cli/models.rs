//! Modelos que o Claude Code oferece, pela abertura do protocolo de controle: nenhuma
//! mensagem vai a um modelo, então a consulta não gasta uso.

use super::{command, find_cli};
use crate::application::{AppError, AppResult};
use crate::domain::account::ModelOption;
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const TIMEOUT: Duration = Duration::from_secs(30);
/// Tempo para o CLI encerrar sozinho depois da resposta.
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);
const INITIALIZE: &str = r#"{"type":"control_request","request_id":"models","request":{"subtype":"initialize"}}"#;

pub async fn list(config_dir: Option<&str>) -> AppResult<Vec<ModelOption>> {
    let cli = find_cli().ok_or_else(|| AppError("O Claude Code não está instalado neste computador.".into()))?;
    let failed = |e: std::io::Error| AppError(format!("Não foi possível listar os modelos: {e}"));
    let mut child = command(&cli, config_dir)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--no-session-persistence", "--strict-mcp-config"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(AppError("Sem acesso à entrada e à saída do Claude Code.".into()));
    };
    stdin.write_all(format!("{INITIALIZE}\n").as_bytes()).await.map_err(failed)?;
    let mut lines = BufReader::new(stdout).lines();
    let read = async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(models) = parse_models(&line) {
                return Some(models);
            }
        }
        None
    };
    let found = tokio::time::timeout(TIMEOUT, read).await;
    // Sem mais entrada, o CLI encerra sozinho. Ele responde com o que tem em cache e o renova em
    // segundo plano: encerrado à força aqui, seguiria informando os modelos antigos.
    drop(stdin);
    tokio::spawn(async move {
        if tokio::time::timeout(EXIT_TIMEOUT, child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    });
    match found {
        Ok(Some(models)) => Ok(models),
        Ok(None) => Err(AppError("O Claude Code não informou os modelos.".into())),
        Err(_) => Err(AppError("O Claude Code demorou demais para listar os modelos.".into())),
    }
}

/// Modelos na resposta à abertura; `None` se a linha for outra coisa. O item "default" fica
/// de fora: repete um dos outros.
fn parse_models(line: &str) -> Option<Vec<ModelOption>> {
    let value: Value = serde_json::from_str(line).ok()?;
    let models = value["response"]["response"]["models"].as_array()?;
    Some(
        models
            .iter()
            .filter_map(|m| {
                let id = m["value"].as_str().filter(|id| *id != "default")?;
                Some(ModelOption {
                    id: without_date(id).into(),
                    label: m["displayName"].as_str().unwrap_or(id).into(),
                    older: m["overflow"].as_bool().unwrap_or(false),
                })
            })
            .collect(),
    )
}

/// "claude-haiku-4-5-20251001" vira "claude-haiku-4-5", como o Lume já grava nas conversas.
fn without_date(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((base, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Formato conferido com o CLI 2.1.354.
    #[test]
    fn reads_current_and_older_models_from_the_initialize_response() {
        let line = r#"{"type":"control_response","response":{"subtype":"success","request_id":"models","response":{"models":[
            {"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default (recommended)"},
            {"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus 5.6"},
            {"value":"claude-haiku-4-5-20251001","displayName":"Haiku 4.5","overflow":true}]}}}"#;
        let option = |id: &str, label: &str, older| ModelOption { id: id.into(), label: label.into(), older };
        assert_eq!(parse_models(line), Some(vec![option("opus", "Opus 5.6", false), option("claude-haiku-4-5", "Haiku 4.5", true)]));
        assert_eq!(parse_models(r#"{"type":"system","subtype":"init"}"#), None);
        assert_eq!(parse_models("não é JSON"), None);
    }

    #[tokio::test]
    #[ignore = "usa o Claude Code real"]
    async fn real_cli_lists_its_models() {
        let models = list(None).await.unwrap();
        println!("{models:?}");
        assert!(models.iter().any(|m| m.id == "opus" && !m.older));
        assert!(models.iter().any(|m| m.older), "com login, vêm também as versões anteriores");
    }
}
