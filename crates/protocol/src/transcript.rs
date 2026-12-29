//! Session transcripts (cortadis-com/daemon#11): one per agent session,
//! kept on the owner's machine, encrypted at rest, pruned by the agent's
//! `transcript_keep_days` and `transcript_max_mb`, and uploaded only when
//! the agent's `sync` is `on`.
//!
//! A transcript is a list of [`Record`]s in the order they happened:
//! the session start, prompts with their origin, output lines per stream,
//! tool calls, decisions and their answers, turn ends with usage, and the
//! session end. Secrets (harness tokens, secret `env` values) are replaced
//! with `[redacted]` before a record is stored.

use serde::{Deserialize, Serialize};

use crate::agent::Origin;
use crate::events::OutputStream;
use crate::harness::Usage;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptListParams {
    pub agent: String,
}

/// One session's transcript, newest first in `transcript.list`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptInfo {
    /// Stable id, `<start unix secs>-<session>`; pass it to `transcript.get`.
    pub id: String,
    /// The daemon's session number (restarts at 1 with the daemon).
    pub session: u64,
    pub harness: String,
    /// Unix seconds.
    pub started_at: u64,
    /// Unix seconds; absent while the session runs (or if the daemon died).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// Bytes on disk (encrypted).
    pub size: u64,
    /// Prompt turns that ended.
    pub turns: u32,
    pub records: u64,
    /// The session is still running.
    #[serde(default)]
    pub active: bool,
    /// Uploaded to Cortadis (`sync = on`).
    #[serde(default)]
    pub synced: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGetParams {
    pub agent: String,
    /// A [`TranscriptInfo::id`], a session number (its newest transcript),
    /// or `last`.
    pub session: String,
    /// First record (its `seq`), default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
    /// At most this many records, default (and max) 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TranscriptPage {
    pub info: TranscriptInfo,
    pub records: Vec<Record>,
    /// Pass as `from` for the next page; absent at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    /// One JSON [`Record`] per line.
    #[default]
    Jsonl,
    Markdown,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptExportParams {
    pub agent: String,
    /// As in [`TranscriptGetParams::session`].
    pub session: String,
    #[serde(default)]
    pub format: ExportFormat,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TranscriptExportResult {
    pub id: String,
    pub format: ExportFormat,
    pub content: String,
}

/// One transcript entry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    /// Position in the transcript, from 0.
    pub seq: u64,
    /// Unix milliseconds.
    pub at: u64,
    #[serde(flatten)]
    pub entry: Entry,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry {
    Start {
        session: u64,
        harness: String,
        pid: u32,
    },
    /// A prompt sent to the harness.
    Prompt {
        text: String,
        origin: Origin,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<String>,
    },
    /// A complete line of output.
    Output { stream: OutputStream, text: String },
    /// A tool call started or changed.
    Tool {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    Decision {
        id: String,
        kind: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
    },
    Answer {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        by: String,
        via: String,
    },
    TurnEnded {
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    End {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_json_shape() {
        let r = Record {
            seq: 3,
            at: 1000,
            entry: Entry::Output {
                stream: OutputStream::Agent,
                text: "hi".into(),
            },
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"seq": 3, "at": 1000, "type": "output", "stream": "agent", "text": "hi"})
        );
        assert_eq!(serde_json::from_value::<Record>(v).unwrap(), r);
    }
}
