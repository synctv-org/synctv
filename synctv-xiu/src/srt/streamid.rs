use std::fmt;

use crate::srt::stream_key::StreamKey;

use crate::srt::errors::SrtError;
use crate::srt::packet::{MAX_STREAM_ID_LEN, RejectReason, ServerRejectReason};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SrtStreamMode {
    Publish,
    Play,
}

impl SrtStreamMode {
    #[inline]
    pub const fn as_acl_mode(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Play => "request",
        }
    }

    #[inline]
    pub const fn is_pull(self) -> bool {
        matches!(self, Self::Play)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamIdInfo {
    pub mode: SrtStreamMode,
    pub key: StreamKey,
    pub username: Option<String>,
    /// Preserved URL query parameters (e.g. `token=abc`) for direct `commonlib::auth::Auth` verification.
    pub raw_query: Option<String>,
}

impl StreamIdInfo {
    /// Parses an SRT `StreamID` supporting all three ecosystem conventions:
    /// 1. Standard SRT `#!::` Access Control syntax (`#!::r=app/stream,m=publish,u=user,s=token`)
    /// 2. Prefix shorthand (`publish:app/stream`, `push:app/stream`, `play:app/stream`, `read:app/stream`)
    /// 3. Path / URL query shorthand (`[srt://host:port/]app/stream?mode=publish&token=xxx`)
    pub fn parse(raw: &str) -> Result<Self, SrtError> {
        if raw.len() > MAX_STREAM_ID_LEN {
            return Err(SrtError::StreamIdTooLong(raw.len()));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(rejected(
                ServerRejectReason::BadRequest,
                "empty SRT StreamID",
            ));
        }

        if let Some(acl_body) = trimmed.strip_prefix("#!::") {
            Self::parse_standard_acl(acl_body)
        } else if !starts_with_srt_scheme(trimmed) && has_colon_prefix(trimmed) {
            Self::parse_colon_prefix(trimmed)
        } else {
            Self::parse_path_or_url(trimmed)
        }
    }

    /// Formats `StreamIdInfo` into canonical SRT `#!::` Access Control syntax (for Caller / Relay).
    pub fn to_standard_acl_string(&self) -> String {
        let mut out = String::with_capacity(64);
        out.push_str("#!::r=");
        out.push_str(self.key.app());
        out.push('/');
        out.push_str(self.key.stream());
        if let Some(q) = &self.raw_query
            && !q.is_empty()
        {
            out.push('?');
            out.push_str(q);
        }
        out.push_str(",m=");
        out.push_str(self.mode.as_acl_mode());
        if let Some(u) = &self.username
            && !u.is_empty()
        {
            out.push_str(",u=");
            out.push_str(u);
        }
        out
    }

    fn parse_standard_acl(acl_body: &str) -> Result<Self, SrtError> {
        if acl_body.is_empty() {
            return Err(rejected(
                ServerRejectReason::BadRequest,
                "empty #!:: StreamID body",
            ));
        }

        let mut resource: Option<&str> = None;
        let mut mode = SrtStreamMode::Play;
        let mut username: Option<String> = None;
        let mut session_secret: Option<&str> = None;

        for entry in acl_body.split(',') {
            let Some((k, v)) = entry.split_once('=') else {
                return Err(rejected(
                    ServerRejectReason::BadRequest,
                    format!("malformed StreamID ACL entry '{entry}'"),
                ));
            };
            if k.is_empty() {
                return Err(rejected(
                    ServerRejectReason::BadRequest,
                    "empty key in StreamID ACL",
                ));
            }
            match k {
                "r" => resource = Some(v),
                "m" => {
                    mode = match v {
                        "publish" => SrtStreamMode::Publish,
                        "request" => SrtStreamMode::Play,
                        other => {
                            return Err(rejected(
                                ServerRejectReason::BadMode,
                                format!("unsupported StreamID mode 'm={other}'"),
                            ));
                        }
                    };
                }
                "t" => match v {
                    "stream" => {}
                    other => {
                        return Err(rejected(
                            ServerRejectReason::NotSupMedia,
                            format!("unsupported StreamID media type 't={other}'"),
                        ));
                    }
                },
                "u" if !v.is_empty() => {
                    username = Some(v.to_string());
                }
                "s" if !v.is_empty() => {
                    session_secret = Some(v);
                }
                _ => {}
            }
        }

        let Some(res) = resource.filter(|r| !r.is_empty()) else {
            return Err(rejected(
                ServerRejectReason::BadRequest,
                "missing resource 'r=' in #!:: StreamID",
            ));
        };

        let (path_part, query_opt) = split_path_query(res);
        let key = parse_stream_key(path_part)?;

        let mut raw_query = query_opt.filter(|q| !q.is_empty()).map(str::to_string);
        if let Some(tok) = session_secret {
            let has_token = raw_query
                .as_deref()
                .is_some_and(|q| query_has_key(q, "token"));
            if !has_token {
                raw_query = Some(match raw_query {
                    Some(existing) => format!("{existing}&token={tok}"),
                    None => format!("token={tok}"),
                });
            }
        }

        Ok(Self {
            mode,
            key,
            username,
            raw_query,
        })
    }

    fn parse_colon_prefix(input: &str) -> Result<Self, SrtError> {
        let Some((prefix, rest)) = input.split_once(':') else {
            return Err(rejected(
                ServerRejectReason::BadRequest,
                "expected colon prefix",
            ));
        };

        let mode = if prefix.eq_ignore_ascii_case("publish") || prefix.eq_ignore_ascii_case("push")
        {
            SrtStreamMode::Publish
        } else if prefix.eq_ignore_ascii_case("play")
            || prefix.eq_ignore_ascii_case("read")
            || prefix.eq_ignore_ascii_case("request")
        {
            SrtStreamMode::Play
        } else if prefix.eq_ignore_ascii_case("file") {
            return Err(rejected(
                ServerRejectReason::NotSupMedia,
                "file mode is not supported",
            ));
        } else {
            return Err(rejected(
                ServerRejectReason::BadMode,
                format!("unsupported StreamID prefix '{prefix}:'"),
            ));
        };

        let (path_part, query_opt) = split_path_query(rest);
        let key = parse_stream_key(path_part)?;
        let raw_query = query_opt.filter(|q| !q.is_empty()).map(str::to_string);

        Ok(Self {
            mode,
            key,
            username: None,
            raw_query,
        })
    }

    fn parse_path_or_url(input: &str) -> Result<Self, SrtError> {
        let remainder = if starts_with_srt_scheme(input) {
            let after_scheme = &input["srt://".len()..];
            let Some((_authority, path_and_query)) = after_scheme.split_once('/') else {
                return Err(rejected(
                    ServerRejectReason::BadRequest,
                    "missing stream path in srt:// URL StreamID",
                ));
            };
            path_and_query
        } else {
            input
        };

        let (path_part, query_opt) = split_path_query(remainder);
        let key = parse_stream_key(path_part)?;

        let mut mode = SrtStreamMode::Play;
        if let Some(q) = query_opt {
            for pair in q.split('&') {
                if pair.is_empty() {
                    continue;
                }
                if let Some((k, v)) = pair.split_once('=') {
                    if k.eq_ignore_ascii_case("t") || k.eq_ignore_ascii_case("type") {
                        if !v.eq_ignore_ascii_case("stream") {
                            return Err(rejected(
                                ServerRejectReason::NotSupMedia,
                                format!("unsupported media type '{k}={v}'"),
                            ));
                        }
                    } else if k.eq_ignore_ascii_case("mode") || k.eq_ignore_ascii_case("m") {
                        if v.eq_ignore_ascii_case("publish") || v.eq_ignore_ascii_case("push") {
                            mode = SrtStreamMode::Publish;
                        } else if v.eq_ignore_ascii_case("play")
                            || v.eq_ignore_ascii_case("read")
                            || v.eq_ignore_ascii_case("request")
                        {
                            mode = SrtStreamMode::Play;
                        } else {
                            return Err(rejected(
                                ServerRejectReason::BadMode,
                                format!("unsupported query mode '{k}={v}'"),
                            ));
                        }
                    }
                }
            }
        }

        let raw_query = query_opt.filter(|q| !q.is_empty()).map(str::to_string);
        Ok(Self {
            mode,
            key,
            username: None,
            raw_query,
        })
    }
}

impl fmt::Display for StreamIdInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_standard_acl_string())
    }
}

#[inline]
fn starts_with_srt_scheme(s: &str) -> bool {
    s.len() >= 6 && s.as_bytes()[..6].eq_ignore_ascii_case(b"srt://")
}

#[inline]
fn has_colon_prefix(s: &str) -> bool {
    match s.find([':', '/', '?']) {
        Some(idx) => s.as_bytes()[idx] == b':',
        None => false,
    }
}

#[inline]
fn split_path_query(s: &str) -> (&str, Option<&str>) {
    match s.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (s, None),
    }
}

#[inline]
fn query_has_key(query: &str, target_key: &str) -> bool {
    query
        .split('&')
        .any(|pair| pair.split_once('=').map(|(k, _)| k) == Some(target_key))
}

fn parse_stream_key(path: &str) -> Result<StreamKey, SrtError> {
    StreamKey::from_path(path)
        .map_err(|err| rejected(ServerRejectReason::BadRequest, err.to_string()))
}

fn rejected(reason: ServerRejectReason, detail: impl Into<String>) -> SrtError {
    SrtError::StreamIdRejected {
        reason: RejectReason::Server(reason),
        detail: detail.into(),
    }
}
