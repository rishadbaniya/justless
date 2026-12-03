//! The client side of the proxy: one blocking ureq agent that forwards requests as
//! sent and hands back a streaming response.

use std::io::Read;
use std::time::Duration;

use anyhow::{Result, bail};
use ureq::config::AutoHeaderValue;
use ureq::http::{self, HeaderName, HeaderValue};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body, SendBody};

pub struct Upstream {
    agent: Agent,
    /// Scheme, authority and optional path prefix, without a trailing slash.
    pub base: String,
}

pub enum Outbound<'a> {
    Bytes(&'a [u8]),
    /// A body streamed through, with its declared length when it had one;
    /// otherwise it is sent chunked.
    Stream(&'a mut dyn Read, Option<u64>),
}

pub enum SendError {
    /// The request could not be expressed, such as a header value HTTP rejects.
    Request(String),
    /// The upstream could not be reached or failed before a response arrived.
    Upstream(String),
}

impl Upstream {
    pub fn new(base: &str) -> Result<Self> {
        let base = base.trim_end_matches('/').to_owned();
        // The URL is printed and logged, so it must not carry credentials.
        let authority = base
            .split_once("://")
            .map_or(base.as_str(), |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or_default();
        if authority.contains('@') {
            bail!("the upstream URL cannot contain credentials; the client's headers carry them");
        }
        let shown = base.split(['?', '#']).next().unwrap_or(&base);
        let uri: http::Uri = match base.parse() {
            Ok(uri) => uri,
            Err(error) => bail!("invalid upstream URL {shown}: {error}"),
        };
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            bail!("the upstream URL must start with http:// or https://: {shown}");
        }
        if uri.query().is_some() {
            bail!("the upstream URL cannot have a query: {shown}");
        }
        let config = Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            // Add nothing the client did not send.
            .user_agent(AutoHeaderValue::None)
            .accept(AutoHeaderValue::None)
            .accept_encoding(AutoHeaderValue::None)
            .tls_config(
                TlsConfig::builder()
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build();
        Ok(Self {
            agent: Agent::new_with_config(config),
            base,
        })
    }

    /// The upstream host and port, for refusing to forward to ourselves.
    pub fn authority(&self) -> Option<(String, u16)> {
        let uri: http::Uri = self.base.parse().ok()?;
        let default = if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        };
        Some((
            uri.host()?.to_ascii_lowercase(),
            uri.port_u16().unwrap_or(default),
        ))
    }

    /// The URL a request target is forwarded to: the base, its path prefix
    /// included, followed by the target exactly as the client sent it, query and
    /// all. Nothing is added or removed, so a client whose base URL is the proxy's
    /// address plus some path reaches the same path here.
    pub fn url(&self, target: &str) -> String {
        format!("{}{target}", self.base)
    }

    pub fn send(
        &self,
        method: &str,
        target: &str,
        headers: &[(String, Vec<u8>)],
        body: Outbound,
    ) -> Result<http::Response<Body>, SendError> {
        if !target.starts_with('/') {
            return Err(SendError::Request(
                "request target must start with '/'".to_owned(),
            ));
        }
        let mut builder = http::Request::builder()
            .method(method)
            .uri(self.url(target));
        for (name, value) in headers {
            if super::http::hop_by_hop(name)
                || ["host", "content-length", "expect"]
                    .iter()
                    .any(|n| name.eq_ignore_ascii_case(n))
            {
                continue;
            }
            let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_bytes(value),
            ) else {
                return Err(SendError::Request(format!("invalid header {name}")));
            };
            builder = builder.header(name, value);
        }
        let result = match body {
            Outbound::Bytes(bytes) => {
                let needs_body = matches!(method, "POST" | "PUT" | "PATCH");
                if bytes.is_empty() && !needs_body {
                    builder.body(SendBody::none()).map(|r| self.agent.run(r))
                } else {
                    builder.body(bytes).map(|r| self.agent.run(r))
                }
            }
            Outbound::Stream(reader, length) => {
                // ureq keeps an explicit Content-Length instead of chunking.
                if let Some(length) = length {
                    builder = builder.header(http::header::CONTENT_LENGTH, length);
                }
                builder
                    .body(SendBody::from_reader(reader))
                    .map(|r| self.agent.run(r))
            }
        };
        match result {
            Err(error) => Err(SendError::Request(error.to_string())),
            Ok(Err(error)) => Err(SendError::Upstream(error.to_string())),
            Ok(Ok(response)) => Ok(response),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_the_base_and_the_target_without_adding_or_dropping_a_segment() {
        let cases = [
            (
                "https://api.openai.com/v1",
                "/responses",
                "https://api.openai.com/v1/responses",
            ),
            (
                "https://api.openai.com/v1/",
                "/responses",
                "https://api.openai.com/v1/responses",
            ),
            (
                "https://api.openai.com",
                "/v1/responses",
                "https://api.openai.com/v1/responses",
            ),
            (
                "https://gateway.example/openai/v1",
                "/chat/completions",
                "https://gateway.example/openai/v1/chat/completions",
            ),
            (
                "https://gateway.example/gateway//",
                "/responses",
                "https://gateway.example/gateway/responses",
            ),
            (
                "http://127.0.0.1:8080",
                "/v1/models?client_version=1",
                "http://127.0.0.1:8080/v1/models?client_version=1",
            ),
            (
                "https://generativelanguage.googleapis.com",
                "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            ),
            (
                "https://gateway.example/gemini/",
                "/v1beta/models/gemini-2.5-flash:generateContent",
                "https://gateway.example/gemini/v1beta/models/gemini-2.5-flash:generateContent",
            ),
            (
                "https://api.anthropic.com",
                "/v1/messages?beta=true",
                "https://api.anthropic.com/v1/messages?beta=true",
            ),
        ];
        for (base, target, expected) in cases {
            let upstream = Upstream::new(base).unwrap();
            assert_eq!(upstream.url(target), expected, "{base} + {target}");
        }
    }

    #[test]
    fn refuses_credentials_queries_and_other_schemes() {
        let credentials = concat!("https://user:", "hunter2", "@gateway.example/v1");
        let query_secret = concat!(
            "https://generativelanguage.googleapis.com?key=",
            "AIzaFakeQuerySecret999"
        );
        for (base, error) in [
            (credentials, "cannot contain credentials"),
            (
                "https://api.openai.com/v1?api-version=1",
                "cannot have a query",
            ),
            (query_secret, "cannot have a query"),
            (
                "ftp://api.openai.com/v1",
                "must start with http:// or https://",
            ),
        ] {
            let Err(message) = Upstream::new(base).map(|_| ()) else {
                panic!("{base} was accepted");
            };
            let message = message.to_string();
            assert!(message.contains(error), "{base}: {message}");
            assert!(!message.contains("hunter2"), "{message}");
            assert!(!message.contains("AIzaFakeQuerySecret999"), "{message}");
        }
    }

    #[test]
    fn refuses_non_origin_form_targets_that_alter_authority() {
        let upstream = Upstream::new("http://127.0.0.1").unwrap();
        for target in [
            "@127.0.0.1:1/v1/responses",
            ".invalid/v1/responses",
            ":1/v1/responses",
            "http://127.0.0.1:1/v1/responses",
        ] {
            let result = upstream.send("POST", target, &[], Outbound::Bytes(b"{}"));
            assert!(
                matches!(result, Err(SendError::Request(_))),
                "{target} was not rejected as a bad request target"
            );
        }
    }
}
