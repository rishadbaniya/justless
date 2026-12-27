//! Secret redaction for captured command output.
//!
//! Bytes from a process Justless ran reach the agent only through Justless, so every
//! view of a run reads them through [`Reader`] or [`Redactor::bytes`]. Each detected
//! secret becomes a marker such as `[redacted:github-token:4f1c]` and line breaks are
//! never added or removed, so line numbers match the archive. The archive keeps the
//! original bytes, and `log --unredacted` replays them. Source views stay exact: edits
//! verify revisions over exact bytes, and the agent can open those files itself.
//!
//! Detection is layered for speed. A literal prefilter runs over newline-aligned
//! blocks, and only the lines it hits go through a `RegexSet` that selects the rules
//! to run. Clean bytes pass through untouched.
//!
//! Invariants the rules keep, which the long-line windows rely on:
//! - every rule's context before the secret is under 200 bytes and holds no newline;
//! - no real secret format exceeds 8 KiB (`HOLD`);
//! - no secret class contains a newline, and none of the token rules contains a quote.
//!
//! Token formats follow the gitleaks default rules (MIT licensed,
//! <https://github.com/gitleaks/gitleaks>), with a prefix plus a minimum length rather
//! than exact vendor lengths.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use anyhow::{Result, anyhow, ensure};
use clap::Arg;
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::workspace::Workspace;

/// Bump whenever a built-in rule changes, so archives scanned clean are scanned again.
const RULES_VERSION: &str = "8";
const READ_SIZE: usize = 64 * 1024;
/// Lines longer than this are redacted in windows instead of being held whole.
const WINDOW: usize = 1024 * 1024;
/// Bytes at the end of each window that are scanned again with the next one.
const HOLD: usize = 8 * 1024;
/// A private key block longer than this many lines ends the block.
const PEM_LINES: usize = 1024;
/// A private key block holding more than this many bytes ends, so memory stays bounded.
const PEM_BYTES: usize = 256 * 1024;
/// A key body line with more base64 than this is not key material.
const PEM_LINE_BYTES: usize = 16 * 1024;
/// Wrapped base64 is at most this wide; a longer first line starts no block.
const WRAP_WIDTH: usize = 128;
/// Text before a key header longer than this is not treated as a line prefix.
const PREFIX_BYTES: usize = 256;

const TRIGGERS: &[&str] = &[
    "AKIA",
    "ASIA",
    "ABIA",
    "ACCA",
    "A3T",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "gldt-",
    "glrt-",
    "glptt-",
    "glimt-",
    "glcbt-",
    "xox",
    "xapp-",
    "hooks.slack.com",
    "sk_live_",
    "rk_live_",
    "sk-",
    "AIza",
    "npm_",
    "hf_",
    "pypi-Ag",
    "eyJ",
    "whsec_",
    "sbp_",
    "sb_secret_",
    "vcp_",
    "vck_",
    "vca_",
    "vercel_",
    "gsk_",
    "xai-",
    "pplx-",
    "r8_",
    "fw_",
    "ya29.",
    "SG.",
    "dapi",
    "dop_v1_",
    "doo_v1_",
    "dor_v1_",
    "tskey-",
    "lin_api_",
    "cio",
    "dp.st.",
    "dp.pt.",
    "dp.ct.",
    "dp.sa.",
    "pscale_",
    "AGE-SECRET-KEY-1",
    "hvs.",
    "hvb.",
    "hvr.",
    "shpat_",
    "shpca_",
    "shppa_",
    "shpss_",
    "rubygems_",
    "PMAK-",
    "re_",
    "phx_",
    "napi_",
    "fo1_",
    "fm2_",
    "cfut_",
    "cfat_",
    "glc_",
    "glsa_",
    "ATATT3xFfGF0",
    "ntn_",
    "sntrys_",
    "sntryu_",
    "GOCSPX-",
    "dckr_pat_",
    "dckr_oat_",
    ".atlasv1.",
    "ops_eyJ",
    "pul-",
    "pcsk_",
    "lsv2_pt_",
    "lsv2_sk_",
    "://",
    "-----BEGIN",
    // A footer can end key body lines whose header is out of view.
    "-----END",
    "LS0tLS1CRUdJTi",
];
const KEYWORDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "api-key",
    "api.key",
    "apikey",
    "access_key",
    "access-key",
    "access.key",
    "accesskey",
    "private_key",
    "private-key",
    "private.key",
    "privatekey",
    "signing_key",
    "signing-key",
    "signing.key",
    "signingkey",
    "encryption_key",
    "encryption-key",
    "encryption.key",
    "encryptionkey",
    "master_key",
    "master-key",
    "master.key",
    "masterkey",
    "service_role_key",
    "service-role-key",
    "service.role.key",
    "servicerolekey",
    "role_key",
    "role-key",
    "role.key",
    "rolekey",
    "auth_key",
    "auth-key",
    "auth.key",
    "authkey",
    "credential",
    "authorization",
    "bearer",
    "passphrase",
    "pass_phrase",
    "pass-phrase",
    "pass.phrase",
];

#[derive(Clone, Copy)]
enum Check {
    None,
    /// Minimum Shannon entropy in bits per byte.
    Entropy(f64),
    /// Entropy, at least one letter and one digit, and not shaped like a name or path.
    Generic(f64),
    /// At least 32 base64 bytes of key material.
    PemBody,
    /// Base64 whose decoded start names a private key.
    PemBase64,
}

struct Spec {
    kind: &'static str,
    pattern: &'static str,
    check: Check,
    /// The secret's byte class, used to absorb a value that runs past a window.
    tail: &'static str,
}

const SPECS: &[Spec] = &[
    Spec {
        kind: "private-key",
        pattern: r#"(?-u)-----BEGIN[ A-Z0-9_-]{0,40}PRIVATE KEY(?: BLOCK)?-----(?P<s>(?:(?:\\[nr]|\s)*(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset|MessageID):[^\\"\r\n]*)*(?:\\[nr]|[A-Za-z0-9+/=\s])+?)-----END[ A-Z0-9_-]{0,40}PRIVATE KEY(?: BLOCK)?-----"#,
        check: Check::PemBody,
        tail: r"[A-Za-z0-9+/=\\]",
    },
    // A header followed by key material on the same line with no END after it.
    Spec {
        kind: "private-key",
        pattern: r#"(?-u)-----BEGIN[ A-Z0-9_-]{0,40}PRIVATE KEY(?: BLOCK)?-----(?P<s>(?:(?:\\[nr])*(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset|MessageID):[^\\"\r\n]*(?:\\[nr])+)*(?:\\[nr]|[A-Za-z0-9+/=])+)"#,
        check: Check::PemBody,
        tail: r"[A-Za-z0-9+/=\\]",
    },
    Spec {
        kind: "private-key",
        pattern: r"(?-u)(?P<s>LS0tLS1CRUdJTi[A-Za-z0-9+/]{40,}={0,2})",
        check: Check::PemBase64,
        tail: r"[A-Za-z0-9+/=]",
    },
    Spec {
        kind: "aws-access-key",
        pattern: r"(?-u)\b(?P<s>(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16})\b",
        check: Check::Entropy(3.0),
        tail: r"[A-Z2-7]",
    },
    Spec {
        kind: "github-token",
        pattern: r"(?-u)\b(?P<s>(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{82,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_]",
    },
    Spec {
        kind: "gitlab-token",
        pattern: r"(?-u)\b(?P<s>gl(?:pat|dt|rt|ptt|imt|cbt)-[A-Za-z0-9_-]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "slack-token",
        pattern: r"(?-u)\b(?P<s>xox[abposre]-[A-Za-z0-9-]{10,}|xapp-[0-9]-[A-Za-z0-9-]{10,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9-]",
    },
    Spec {
        kind: "slack-webhook",
        pattern: r"(?-u)hooks\.slack\.com/(?:services|workflows|triggers)/(?P<s>[A-Za-z0-9+/_-]{20,})",
        check: Check::None,
        tail: r"[A-Za-z0-9+/_-]",
    },
    Spec {
        kind: "stripe-key",
        pattern: r"(?-u)\b(?P<s>[rs]k_live_[A-Za-z0-9]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "anthropic-key",
        pattern: r"(?-u)\b(?P<s>sk-ant-[a-z]{2,8}[0-9]{2}-[A-Za-z0-9_-]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "openai-key",
        pattern: r"(?-u)\b(?P<s>sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "google-api-key",
        pattern: r"(?-u)(?P<s>AIza[A-Za-z0-9_-]{35})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "npm-token",
        pattern: r"(?-u)\b(?P<s>npm_[A-Za-z0-9]{36})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "pypi-token",
        pattern: r"(?-u)(?P<s>pypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{50,})",
        check: Check::None,
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "huggingface-token",
        pattern: r"(?-u)\b(?P<s>hf_[A-Za-z]{34})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z]",
    },
    Spec {
        kind: "jwt",
        pattern: r"(?-u)\b(?P<s>eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "webhook-secret",
        pattern: r"(?-u)\b(?P<s>whsec_[A-Za-z0-9+/=_-]{24,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9+/=_-]",
    },
    Spec {
        kind: "supabase-key",
        pattern: r"(?-u)\b(?P<s>sbp_[a-f0-9]{40}\b|sb_secret_[A-Za-z0-9_-]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "vercel-token",
        pattern: r"(?-u)\b(?P<s>vc[pka]_[A-Za-z0-9]{20,}|vercel_[A-Za-z0-9_-]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "openrouter-key",
        pattern: r"(?-u)\b(?P<s>sk-or-v1-[a-f0-9]{64})\b",
        check: Check::Entropy(3.0),
        tail: r"[a-f0-9]",
    },
    Spec {
        kind: "groq-key",
        pattern: r"(?-u)\b(?P<s>gsk_[A-Za-z0-9]{48,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "xai-key",
        pattern: r"(?-u)\b(?P<s>xai-[A-Za-z0-9]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "perplexity-key",
        pattern: r"(?-u)\b(?P<s>pplx-[A-Za-z0-9]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "replicate-token",
        pattern: r"(?-u)\b(?P<s>r8_[A-Za-z0-9]{36,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "fireworks-key",
        pattern: r"(?-u)\b(?P<s>fw_[A-Za-z0-9]{20,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "google-oauth-token",
        pattern: r"(?-u)\b(?P<s>ya29\.[A-Za-z0-9._-]{50,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9._-]",
    },
    Spec {
        kind: "sendgrid-key",
        pattern: r"(?-u)\b(?P<s>SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9._-]",
    },
    Spec {
        kind: "databricks-token",
        pattern: r"(?-u)\b(?P<s>dapi[a-f0-9]{32}(?:-[0-9])?)\b",
        check: Check::Entropy(3.0),
        tail: r"[a-f0-9-]",
    },
    Spec {
        kind: "digitalocean-token",
        pattern: r"(?-u)\b(?P<s>do[por]_v1_[a-f0-9]{64})\b",
        check: Check::Entropy(3.0),
        tail: r"[a-f0-9]",
    },
    Spec {
        kind: "tailscale-key",
        pattern: r"(?-u)\b(?P<s>tskey-(?:auth|api|client)-[A-Za-z0-9_-]{14,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "linear-key",
        pattern: r"(?-u)\b(?P<s>lin_api_[A-Za-z0-9]{40})\b",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "crates-io-token",
        pattern: r"(?-u)\b(?P<s>cio[A-Za-z0-9]{32})\b",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "doppler-token",
        pattern: r"(?-u)\b(?P<s>dp\.(?:st|pt|ct|sa)\.(?:[A-Za-z0-9_-]{1,32}\.)?[A-Za-z0-9_-]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "planetscale-token",
        pattern: r"(?-u)\b(?P<s>pscale_(?:tkn|pw|oauth)_[A-Za-z0-9_-]{32,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "age-secret-key",
        pattern: r"(?-u)\b(?P<s>AGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58})\b",
        check: Check::Entropy(3.0),
        tail: r"[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]",
    },
    Spec {
        kind: "vault-token",
        pattern: r"(?-u)\b(?P<s>hv[sbr]\.[A-Za-z0-9_-]{24,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "shopify-token",
        pattern: r"(?-u)\b(?P<s>shp(?:at|ca|pa|ss)_[0-9a-fA-F]{32})\b",
        check: Check::Entropy(3.0),
        tail: r"[0-9a-fA-F]",
    },
    Spec {
        kind: "rubygems-key",
        pattern: r"(?-u)\b(?P<s>rubygems_[0-9a-f]{48})\b",
        check: Check::Entropy(3.0),
        tail: r"[0-9a-f]",
    },
    Spec {
        kind: "postman-key",
        pattern: r"(?-u)\b(?P<s>PMAK-[0-9a-fA-F]{24}-[0-9a-fA-F]{34})\b",
        check: Check::Entropy(3.0),
        tail: r"[0-9a-fA-F-]",
    },
    Spec {
        kind: "resend-key",
        pattern: r"(?-u)\b(?P<s>re_[A-Za-z0-9]{8}_[A-Za-z0-9]{20,})\b",
        check: Check::Entropy(3.5),
        tail: r"[A-Za-z0-9_]",
    },
    Spec {
        kind: "posthog-key",
        pattern: r"(?-u)\b(?P<s>phx_[A-Za-z0-9]{30,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "neon-key",
        pattern: r"(?-u)\b(?P<s>napi_[a-z0-9]{40,})\b",
        check: Check::Entropy(3.0),
        tail: r"[a-z0-9]",
    },
    Spec {
        kind: "flyio-token",
        pattern: r"(?-u)\b(?P<s>fo1_[A-Za-z0-9_-]{32,}|fm2_[A-Za-z0-9+/=_-]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9+/=_-]",
    },
    Spec {
        kind: "cloudflare-token",
        pattern: r"(?-u)\b(?P<s>cf[ua]t_[A-Za-z0-9_-]{32,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "grafana-token",
        pattern: r"(?-u)\b(?P<s>glc_[A-Za-z0-9+/=_-]{32,}|glsa_[A-Za-z0-9_]{32,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9+/=_-]",
    },
    Spec {
        kind: "atlassian-token",
        pattern: r"(?-u)\b(?P<s>ATATT3xFfGF0[A-Za-z0-9_=-]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_=-]",
    },
    Spec {
        kind: "notion-token",
        pattern: r"(?-u)\b(?P<s>ntn_[A-Za-z0-9]{40,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9]",
    },
    Spec {
        kind: "sentry-token",
        pattern: r"(?-u)\b(?P<s>sntrys_[A-Za-z0-9+/=_-]{40,}|sntryu_[a-f0-9]{64}\b)",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9+/=_-]",
    },
    Spec {
        kind: "google-oauth-secret",
        pattern: r"(?-u)\b(?P<s>GOCSPX-[A-Za-z0-9_-]{28,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "docker-token",
        pattern: r"(?-u)\b(?P<s>dckr_(?:pat|oat)_[A-Za-z0-9_-]{27,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_-]",
    },
    Spec {
        kind: "terraform-token",
        pattern: r"(?-u)\b(?P<s>[A-Za-z0-9]{14}\.atlasv1\.[A-Za-z0-9_=-]{60,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_=-]",
    },
    Spec {
        kind: "onepassword-token",
        pattern: r"(?-u)\b(?P<s>ops_eyJ[A-Za-z0-9+/=_-]{100,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9+/=_-]",
    },
    Spec {
        kind: "pulumi-token",
        pattern: r"(?-u)\b(?P<s>pul-[a-f0-9]{40})\b",
        check: Check::Entropy(3.0),
        tail: r"[a-f0-9]",
    },
    Spec {
        kind: "pinecone-key",
        pattern: r"(?-u)\b(?P<s>pcsk_[A-Za-z0-9_]{50,})",
        check: Check::Entropy(3.0),
        tail: r"[A-Za-z0-9_]",
    },
    Spec {
        kind: "langsmith-key",
        pattern: r"(?-u)\b(?P<s>lsv2_(?:pt|sk)_[0-9a-f]{32}_[0-9a-f]{10})\b",
        check: Check::Entropy(3.0),
        tail: r"[0-9a-f_]",
    },
    // An image reference such as `docker://ubuntu:22.04@sha256:…` has a tag, not a
    // password, before its digest.
    Spec {
        kind: "url-password",
        pattern: r#"(?i-u)\b[a-z][a-z0-9+.-]{1,20}://[^\s:/?#@'"<>]{0,128}:(?P<s>[^\s/?#@'"<>]{4,256})@(?P<x>sha(?:256|384|512):)?"#,
        check: Check::None,
        tail: r#"[^\s/?#@'"<>]"#,
    },
    Spec {
        kind: "authorization",
        pattern: r#"(?i-u)\b(?:(?:http_)?(?:proxy[-_])?)?authorization(?:\\?["'])?\s{0,3}[:=]\s{0,3}(?:\\?["'])?(?:bearer|token|basic|digest)\s{1,3}(?P<s>[A-Za-z0-9._~+/=-]{8,})"#,
        check: Check::None,
        tail: r"[A-Za-z0-9._~+/=-]",
    },
    Spec {
        kind: "authorization",
        pattern: r"(?i-u)\bbearer\s{1,3}(?P<s>[A-Za-z0-9._~+/-]{16,}=*)",
        check: Check::Generic(3.0),
        tail: r"[A-Za-z0-9._~+/=-]",
    },
    // The value runs to whitespace, a quote or a backslash, so symbols such as `$`,
    // `@` or `(` stay inside it. `n` is the rest of the name, `sep` the separator and
    // `q` an opening quote; `Check::Generic` reads them.
    Spec {
        kind: "secret",
        pattern: r#"(?i-u)(?:password|passwd|pass[_.-]?phrase|secret|token|api[_.-]?key|apikey|access[_.-]?key|private[_.-]?key|signing[_.-]?key|encryption[_.-]?key|master[_.-]?key|service[_.-]?role[_.-]?key|auth[_.-]?key|credentials?)(?P<n>[A-Za-z0-9_.-]{0,20})(?:\\?["'])?\s{0,3}(?P<sep>:=|=>|=|:|%3[dD])\s{0,3}(?P<q>\\?["'`])?(?P<s>[^\s"'`\\]{12,})"#,
        check: Check::Generic(3.5),
        tail: r#"[^\s"'`\\]"#,
    },
    Spec {
        kind: "secret",
        pattern: r#"(?i-u)--[a-z0-9-]{0,30}(?:password|pass-?phrase|secret|token|api-key|signing-key|encryption-key|master-key|service-role-key|auth-key)[a-z0-9-]{0,20}\s{1,3}(?P<q>["'])?(?P<s>[^\s"'`\\]{12,})"#,
        check: Check::Generic(3.5),
        tail: r#"[^\s"'`\\]"#,
    },
];

struct Rule {
    kind: &'static str,
    re: Regex,
    check: Check,
    tail: [bool; 256],
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("built-in pattern {pattern}: {error}"))
}

/// Each rule compiles lazily only when its sound byte pre-filter matches, so
/// clean output and non-matching trigger lines never compile unused regexes.
static RULES: [OnceLock<Rule>; SPECS.len()] = [const { OnceLock::new() }; SPECS.len()];

fn rule(index: usize) -> &'static Rule {
    RULES[index].get_or_init(|| {
        let spec = &SPECS[index];
        let class = compile(&format!("(?-u)^{}$", spec.tail));
        Rule {
            kind: spec.kind,
            re: compile(spec.pattern),
            check: spec.check,
            tail: std::array::from_fn(|byte| class.is_match(&[byte as u8])),
        }
    })
}

#[inline]
fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    if hay.len() < needle.len() {
        return None;
    }
    let last = hay.len() - needle.len();
    let mut i = 0;
    while i <= last {
        let off = hay[i..=last].iter().position(|&b| b == first)?;
        let pos = i + off;
        if hay[pos + 1..pos + needle.len()] == *rest {
            return Some(pos);
        }
        i = pos + 1;
    }
    None
}

#[inline]
fn contains_bytes(hay: &[u8], needle: &[u8]) -> bool {
    find_bytes(hay, needle).is_some()
}

#[inline]
fn contains_any_bytes(hay: &[u8], needles: &[&[u8]]) -> bool {
    needles.iter().any(|needle| contains_bytes(hay, needle))
}

use crate::view_util::find_ascii_ci_bytes as find_ascii_icase;

#[inline]
fn contains_any_ascii_icase(hay: &[u8], needles_lower: &[&[u8]]) -> bool {
    needles_lower
        .iter()
        .any(|needle| find_ascii_icase(hay, needle).is_some())
}

#[inline]
fn rfind_ascii_icase(hay: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() || hay.len() < needle_lower.len() {
        return None;
    }
    let mut i = hay.len() - needle_lower.len();
    loop {
        if hay[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower) {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

#[inline]
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `hay` holds `needle` at an ASCII word boundary with at least
/// `min_len` bytes remaining from the start of `needle`. Sound superset of
/// `(?-u)\b<needle>...` even when `hay` begins mid-line (`pos == 0` passes).
#[inline]
fn has_word_prefix(hay: &[u8], needle: &[u8], min_len: usize) -> bool {
    if hay.len() < min_len {
        return false;
    }
    let limit = hay.len() - min_len;
    let mut i = 0;
    while i <= limit {
        let Some(off) = find_bytes(&hay[i..limit + needle.len()], needle) else {
            return false;
        };
        let pos = i + off;
        if pos == 0 || !is_word_byte(hay[pos - 1]) {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Whether `hay` holds a Resend API key prefix (`\bre_` + 8 ASCII alnum + `_`
/// + at least 20 trailing bytes). Sound superset of the `resend-key` rule.
#[inline]
fn has_resend_prefix(hay: &[u8]) -> bool {
    const MIN_LEN: usize = 32; // "re_" (3) + 8 + "_" (1) + 20
    if hay.len() < MIN_LEN {
        return false;
    }
    let limit = hay.len() - MIN_LEN;
    let mut i = 0;
    while i <= limit {
        let Some(off) = find_bytes(&hay[i..limit + 3], b"re_") else {
            return false;
        };
        let pos = i + off;
        if (pos == 0 || !is_word_byte(hay[pos - 1]))
            && hay[pos + 11] == b'_'
            && hay[pos + 3..pos + 11].iter().all(u8::is_ascii_alphanumeric)
        {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Bitmask of rules in [`SPECS`] that could possibly match `tail`. Every check
/// is a mathematically sound necessary condition (strict superset) of its rule's
/// regex, so a zero bit guarantees the regex cannot match anywhere in `tail`.
fn candidate_rules(tail: &[u8]) -> u64 {
    debug_assert!(SPECS.len() <= 64);
    let len = tail.len();
    if len < 11 {
        return 0;
    }
    let mut mask = 0u64;

    // 0, 1: Single-line PEM private keys (require `-----BEGIN` and `PRIVATE KEY`).
    if len >= 27 && contains_bytes(tail, b"-----BEGIN") && contains_bytes(tail, b"PRIVATE KEY") {
        mask |= 1u64 << 1;
        if len >= 51 && contains_bytes(tail, b"-----END") {
            mask |= 1u64 << 0;
        }
    }
    // 2: Base64-encoded PEM private key (`LS0tLS1CRUdJTi` + >=40 base64 chars).
    if len >= 54 && contains_bytes(tail, b"LS0tLS1CRUdJTi") {
        mask |= 1u64 << 2;
    }
    // 3: AWS access key (`A3T.|AKIA|ASIA|ABIA|ACCA` + 16 chars).
    if len >= 20 && contains_any_bytes(tail, &[b"AKIA", b"ASIA", b"ABIA", b"ACCA", b"A3T"]) {
        mask |= 1u64 << 3;
    }
    // 4: GitHub token (`gh[pousr]_` + >=36 or `github_pat_` + >=82).
    if len >= 40
        && contains_any_bytes(
            tail,
            &[b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_", b"github_pat_"],
        )
    {
        mask |= 1u64 << 4;
    }
    // 5: GitLab token (`gl(pat|dt|rt|ptt|imt|cbt)-` + >=20).
    if len >= 25
        && contains_any_bytes(
            tail,
            &[
                b"glpat-", b"gldt-", b"glrt-", b"glptt-", b"glimt-", b"glcbt-",
            ],
        )
    {
        mask |= 1u64 << 5;
    }
    // 6: Slack token (`xox[abposre]-` + >=10 or `xapp-N-` + >=10).
    if len >= 15 && (contains_bytes(tail, b"xox") || contains_bytes(tail, b"xapp-")) {
        mask |= 1u64 << 6;
    }
    // 7: Slack webhook (`hooks.slack.com/` + `services|workflows|triggers/` + >=20).
    if len >= 45 && contains_bytes(tail, b"hooks.slack.com/") {
        mask |= 1u64 << 7;
    }
    // 8: Stripe key (`[rs]k_live_` + >=20).
    if len >= 28 && contains_bytes(tail, b"k_live_") {
        mask |= 1u64 << 8;
    }
    // 9, 10, 19: Anthropic, OpenAI, and OpenRouter keys (all require `sk-`).
    if len >= 28 && contains_bytes(tail, b"sk-") {
        if len >= 32 && contains_bytes(tail, b"sk-ant-") {
            mask |= 1u64 << 9;
        }
        if contains_any_bytes(
            tail,
            &[b"sk-proj-", b"sk-svcacct-", b"sk-admin-", b"T3BlbkFJ"],
        ) {
            mask |= 1u64 << 10;
        }
        if len >= 73 && contains_bytes(tail, b"sk-or-v1-") {
            mask |= 1u64 << 19;
        }
    }
    // 11: Google API key (`AIza` + 35 chars).
    if len >= 39 && contains_bytes(tail, b"AIza") {
        mask |= 1u64 << 11;
    }
    // 12: npm token (`npm_` + 36 chars).
    if len >= 40 && contains_bytes(tail, b"npm_") {
        mask |= 1u64 << 12;
    }
    // 13: PyPI token (`pypi-AgEIcHlwaS5vcmc` + >=50).
    if len >= 70 && contains_bytes(tail, b"pypi-AgEIcHlwaS5vcmc") {
        mask |= 1u64 << 13;
    }
    // 14: Hugging Face token (`hf_` + 34 letters).
    if len >= 37 && contains_bytes(tail, b"hf_") {
        mask |= 1u64 << 14;
    }
    // 15: JWT (`eyJ` + >=8 + `.eyJ` + >=8 + `.` + >=8 -> >=32 bytes).
    if len >= 32
        && let Some(p) = find_bytes(tail, b"eyJ")
        && len - p >= 32
        && contains_bytes(&tail[p + 11..], b".eyJ")
    {
        mask |= 1u64 << 15;
    }
    // 16: Webhook secret (`whsec_` + >=24 chars).
    if len >= 30 && contains_bytes(tail, b"whsec_") {
        mask |= 1u64 << 16;
    }
    // 17: Supabase key (`sbp_` + 40 hex or `sb_secret_` + >=20 chars).
    if len >= 30
        && (contains_bytes(tail, b"sb_secret_") || (len >= 44 && contains_bytes(tail, b"sbp_")))
    {
        mask |= 1u64 << 17;
    }
    // 18: Vercel token (`vc[pka]_` + >=20 or `vercel_` + >=20).
    if len >= 24 && contains_any_bytes(tail, &[b"vcp_", b"vck_", b"vca_", b"vercel_"]) {
        mask |= 1u64 << 18;
    }
    // 20: Groq key (`gsk_` + >=48 chars).
    if len >= 52 && contains_bytes(tail, b"gsk_") {
        mask |= 1u64 << 20;
    }
    // 21: xAI key (`xai-` + >=40 chars).
    if len >= 44 && contains_bytes(tail, b"xai-") {
        mask |= 1u64 << 21;
    }
    // 22: Perplexity key (`pplx-` + >=40 chars).
    if len >= 45 && contains_bytes(tail, b"pplx-") {
        mask |= 1u64 << 22;
    }
    // 23: Replicate token (`r8_` + >=36 chars).
    if has_word_prefix(tail, b"r8_", 39) {
        mask |= 1u64 << 23;
    }
    // 24: Fireworks key (`fw_` + >=20 chars).
    if has_word_prefix(tail, b"fw_", 23) {
        mask |= 1u64 << 24;
    }
    // 25: Google OAuth2 access token (`ya29.` + >=50 chars).
    if len >= 55 && contains_bytes(tail, b"ya29.") {
        mask |= 1u64 << 25;
    }
    // 26: SendGrid key (`SG.` + 22 + `.` + 43 = 69 chars).
    if has_word_prefix(tail, b"SG.", 69) {
        mask |= 1u64 << 26;
    }
    // 27: Databricks token (`dapi` + 32 hex + optional `-N`).
    if has_word_prefix(tail, b"dapi", 36) {
        mask |= 1u64 << 27;
    }
    // 28: DigitalOcean token (`do[por]_v1_` + 64 hex = 71 chars).
    if len >= 71 && contains_any_bytes(tail, &[b"dop_v1_", b"doo_v1_", b"dor_v1_"]) {
        mask |= 1u64 << 28;
    }
    // 29: Tailscale key (`tskey-(auth|api|client)-` + >=14 -> >=24 chars).
    if len >= 24 && contains_bytes(tail, b"tskey-") {
        mask |= 1u64 << 29;
    }
    // 30: Linear API key (`lin_api_` + 40 chars = 48 chars).
    if len >= 48 && contains_bytes(tail, b"lin_api_") {
        mask |= 1u64 << 30;
    }
    // 31: Crates.io token (`cio` + 32 alnum = 35 chars, anchored at word start).
    if has_word_prefix(tail, b"cio", 35) {
        mask |= 1u64 << 31;
    }
    // 32: Doppler token (`dp.(st|pt|ct|sa).` + >=40 -> >=46 chars).
    if len >= 46 && contains_any_bytes(tail, &[b"dp.st.", b"dp.pt.", b"dp.ct.", b"dp.sa."]) {
        mask |= 1u64 << 32;
    }
    // 33: PlanetScale token (`pscale_(tkn|pw|oauth)_` + >=32 -> >=42 chars).
    if len >= 42 && contains_bytes(tail, b"pscale_") {
        mask |= 1u64 << 33;
    }
    // 34: Age secret key (`AGE-SECRET-KEY-1` + 58 bech32 = 74 chars).
    if len >= 74 && contains_bytes(tail, b"AGE-SECRET-KEY-1") {
        mask |= 1u64 << 34;
    }
    // 35: HashiCorp Vault token (`hv[sbr].` + >=24 chars -> >=28 chars).
    if has_word_prefix(tail, b"hvs.", 28)
        || has_word_prefix(tail, b"hvb.", 28)
        || has_word_prefix(tail, b"hvr.", 28)
    {
        mask |= 1u64 << 35;
    }
    // 36: Shopify token (`shp(at|ca|pa|ss)_` + 32 hex = 38 chars).
    if len >= 38 && contains_any_bytes(tail, &[b"shpat_", b"shpca_", b"shppa_", b"shpss_"]) {
        mask |= 1u64 << 36;
    }
    // 37: RubyGems API key (`rubygems_` + 48 hex = 57 chars).
    if len >= 57 && contains_bytes(tail, b"rubygems_") {
        mask |= 1u64 << 37;
    }
    // 38: Postman API key (`PMAK-` + 24 hex + `-` + 34 hex = 64 chars).
    if len >= 64 && contains_bytes(tail, b"PMAK-") {
        mask |= 1u64 << 38;
    }
    // 39: Resend API key (`re_` + 8 alnum + `_` + >=20 alnum -> >=32 chars).
    if has_resend_prefix(tail) {
        mask |= 1u64 << 39;
    }
    // 40: PostHog personal API key (`phx_` + >=30 alnum -> >=34 chars; excludes `phc_`).
    if has_word_prefix(tail, b"phx_", 34) {
        mask |= 1u64 << 40;
    }
    // 41: Neon Postgres API key (`napi_` + >=40 lower alnum -> >=45 chars).
    if has_word_prefix(tail, b"napi_", 45) {
        mask |= 1u64 << 41;
    }
    // 42: Fly.io token (`fo1_` + >=32 or `fm2_` + >=40).
    if has_word_prefix(tail, b"fo1_", 36) || has_word_prefix(tail, b"fm2_", 44) {
        mask |= 1u64 << 42;
    }
    // 43: Cloudflare API token (`cfut_`/`cfat_` + >=32 -> >=37 chars).
    if len >= 37 && contains_any_bytes(tail, &[b"cfut_", b"cfat_"]) {
        mask |= 1u64 << 43;
    }
    // 44: Grafana Cloud / Service Account token (`glc_` + >=32 or `glsa_` + >=32).
    if has_word_prefix(tail, b"glc_", 36) || has_word_prefix(tail, b"glsa_", 37) {
        mask |= 1u64 << 44;
    }
    // 45: Atlassian Cloud API token (`ATATT3xFfGF0` + >=40 -> >=52 chars).
    if len >= 52 && contains_bytes(tail, b"ATATT3xFfGF0") {
        mask |= 1u64 << 45;
    }
    // 46: Notion integration token (`ntn_` + >=40 -> >=44 chars).
    if has_word_prefix(tail, b"ntn_", 44) {
        mask |= 1u64 << 46;
    }
    // 47: Sentry auth token (`sntrys_` + >=40 -> >=47, or `sntryu_` + 64 hex = 71).
    if (len >= 47 && contains_bytes(tail, b"sntrys_"))
        || (len >= 71 && contains_bytes(tail, b"sntryu_"))
    {
        mask |= 1u64 << 47;
    }
    // 48: Google OAuth 2.0 client secret (`GOCSPX-` + >=28 -> >=35 chars).
    if len >= 35 && contains_bytes(tail, b"GOCSPX-") {
        mask |= 1u64 << 48;
    }
    // 49: Docker Hub access token (`dckr_pat_`/`dckr_oat_` + >=27 -> >=36 chars).
    if len >= 36 && contains_any_bytes(tail, &[b"dckr_pat_", b"dckr_oat_"]) {
        mask |= 1u64 << 49;
    }
    // 50: Terraform Cloud / HCP token (14 alnum + `.atlasv1.` + >=60 -> >=83 chars).
    if len >= 83 && contains_bytes(tail, b".atlasv1.") {
        mask |= 1u64 << 50;
    }
    // 51: 1Password Service Account token (`ops_eyJ` + >=100 -> >=107 chars).
    if len >= 107 && contains_bytes(tail, b"ops_eyJ") {
        mask |= 1u64 << 51;
    }
    // 52: Pulumi access token (`pul-` + 40 hex = 44 chars).
    if has_word_prefix(tail, b"pul-", 44) {
        mask |= 1u64 << 52;
    }
    // 53: Pinecone API key (`pcsk_` + >=50 -> >=55 chars).
    if has_word_prefix(tail, b"pcsk_", 55) {
        mask |= 1u64 << 53;
    }
    // 54: LangSmith API key (`lsv2_pt_`/`lsv2_sk_` + 32 hex + `_` + 10 hex = 51 chars).
    if len >= 51 && contains_any_bytes(tail, &[b"lsv2_pt_", b"lsv2_sk_"]) {
        mask |= 1u64 << 54;
    }
    // 55: URL password (`scheme://user:pass@`: requires `://`, then `:`, >=4 bytes, `@`).
    if let Some(p) = find_bytes(tail, b"://")
        && let Some(at) = tail[p + 3..].iter().rposition(|&b| b == b'@')
        && at >= 5
        && tail[p + 3..p + 3 + at - 4].contains(&b':')
    {
        mask |= 1u64 << 55;
    }
    // 56: Authorization header (case-insensitive `authorization`, then `:`/`=`, scheme, >=8).
    if len >= 28
        && let Some(p) = find_ascii_icase(tail, b"authorization")
        && len - p >= 28
        && tail[p + 13..].iter().any(|&b| b == b':' || b == b'=')
    {
        mask |= 1u64 << 56;
    }
    // 57: Standalone Bearer token (`bearer` + whitespace + >=16 bytes).
    if len >= 23
        && let Some(p) = find_ascii_icase(tail, b"bearer")
        && len - p >= 23
    {
        mask |= 1u64 << 57;
    }
    // 58: Generic secret assignment (`keyword` >=5 bytes, `=`/`:`/`%3D`, value >=12 bytes).
    if len >= 18 {
        let mid = &tail[5..len - 12];
        let sep_pos = mid
            .iter()
            .rposition(|&b| b == b'=' || b == b':')
            .map(|r| 5 + r);
        let pct_pos = (len >= 20 && mid.contains(&b'%'))
            .then(|| rfind_ascii_icase(mid, b"%3d").map(|r| 5 + r))
            .flatten();
        if let Some(sep_end) = sep_pos.max(pct_pos)
            && contains_any_ascii_icase(
                &tail[..sep_end],
                &[b"token", b"secret", b"pass", b"key", b"credential"],
            )
        {
            mask |= 1u64 << 58;
        }
    }
    // 59: CLI secret flag (`--...keyword... <12+ chars>`).
    if len >= 20
        && let Some(p) = find_bytes(tail, b"--")
        && len - p >= 20
        && contains_any_ascii_icase(
            &tail[p + 2..len - 13],
            &[b"token", b"secret", b"pass", b"-key"],
        )
    {
        mask |= 1u64 << 59;
    }

    mask
}

static PREFILTER: LazyLock<Regex> = LazyLock::new(|| {
    let literals: Vec<_> = TRIGGERS.iter().map(|t| regex::escape(t)).collect();
    let words: Vec<_> = KEYWORDS.iter().map(|t| regex::escape(t)).collect();
    compile(&format!(
        "(?-u:{}|(?i:{}))",
        literals.join("|"),
        words.join("|")
    ))
});

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?i-u)example|placeholder|changeme|dummy|redacted|your[_-]|x{6,}|\*{3,}|0{8,}|1234567890|abcdefghij|^\$\{?[A-Za-z_][A-Za-z0-9_]*\}?$|^%[A-Za-z_]+%$|^(?:password|passwd|pass|secret|token|pwd)$",
    )
});
/// Words that make an identifier a name rather than a value.
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?i-u)key|token|secret|private|public|pass|auth|hash|digest|sign|cert|cipher|crypt|seed|salt|nonce|param|config|option|flag|type|buffer|handle|error|result|value|data|info|account|request|response|store",
    )
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| compile(r"(?-u)\x1b\[[0-?]*[ -/]*[@-~]"));
static PEM_BEGIN: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?-u)-----BEGIN[ A-Z0-9_-]{0,40}PRIVATE KEY(?: BLOCK)?-----"));
static PEM_END: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?-u)-----END[ A-Z0-9_-]{0,40}PRIVATE KEY(?: BLOCK)?-----"));
/// What may follow a header that opens a block on the next lines: string syntax only.
static PEM_TAIL: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"(?-u)^(?:\s|\\[nr]|\\|["'`,+;().])*$"#));
/// A body line: optional string syntax around base64 or an RFC 1421 / RFC 4880
/// armor header. The length of the base64 is checked in code, so an unwrapped
/// body still matches.
static PEM_BODY: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?-u)^(\s*["'`]?)([A-Za-z0-9+/=]+|(?:Proc-Type|DEK-Info|Comment|Version|Hash|Charset|MessageID):[^"'`\\]*(?:'[A-Za-z][^"'`\\]*)*|)((?:\\[nr])*\\?["'`]?\s*[,+;)]*\s*\\?)\s*$"#,
    )
});
/// Base64 ending a line, before any string syntax: what a key body line holds after
/// the prefix a tool printed, such as `cat -n`'s line number.
static TAIL_BODY: LazyLock<Regex> =
    LazyLock::new(|| compile(r#"(?-u)([A-Za-z0-9+/=]+)(?:\\[nr])*\\?["'`]?\s*[,+;)]*\s*\\?\s*$"#));
/// A line of wrapped base64, such as the output of `base64` or `openssl base64`.
static ENCODED_LINE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?-u)^\s*([A-Za-z0-9+/]+={0,2})\s*$"));
/// An unquoted value that is code: a call, macro, index, tuple or generic type, such
/// as `hashlib.sha256(x)`, `Token![=](span),`, `buf.read::<u32>()?;`,
/// `&self.0[i2];` or `Option<Ed25519PrivateKey>,`, or a path such as
/// `&secp256k1::SecretKey`. What follows the bracket ends in closing syntax or holds
/// only identifier characters, as when a space cut it off; after a method such as
/// `path.match(` it can be anything. Symbols that code rarely holds, such as `@`, `%`
/// or a `$` outside a macro variable, mark a generated password.
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"(?-u)^[&*!]?(?:::)?(?:(?:[A-Za-z_][A-Za-z0-9_]*(?:(?:\.|::|->)[A-Za-z0-9_]+)*(?:::)?!?)?[(\[<](?:(?:[^@$%^]|\$[A-Za-z_(])*[)\]>,;?{|]|[A-Za-z0-9_.:&*!<(\[]*)|[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)+|[A-Za-z_][A-Za-z0-9_]*(?:\.|->)[A-Za-z_][A-Za-z0-9_]*(?:(?:\.|::|->)[A-Za-z0-9_]+)*[(\[].*)$"#,
    )
});
/// Template and placeholder syntax such as `{token2}`, `${{ secrets.X }}`, `%(pw)s`,
/// `$(cat f)` or `<api-key-1>`, an interpolation such as `${config.url}/token`, or
/// a character class such as `[A-Za-z0-9._~+/-]+`.
static TEMPLATE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?-u)^(?:\$?\{.*\}|%\([A-Za-z_][A-Za-z0-9_]*\)[sdr]|\$\(.*\)|<.*>)$|\$\{[A-Za-z_][A-Za-z0-9_.]*\}|a-z|A-Z|0-9",
    )
});
/// A checksum labelled with its algorithm, such as `sha256=4f9c…` or `sha512-…`.
static DIGEST: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"(?i-u)^(?:sha1|sha224|sha256|sha384|sha512|md5|blake2b?|blake3)[-=:]")
});
/// A file extension ending a name, such as the `.rs` of `token.rs`.
static EXTENSION: LazyLock<Regex> = LazyLock::new(|| compile(r"(?-u)\.[A-Za-z0-9]{1,8}$"));
/// A source file name ending a key, such as `src/to_tokens.rs` in a checksum map.
/// Files that could hold a secret themselves, such as `.txt` or `.env`, are not here.
static SOURCE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?i-u)\.(?:rs|js|mjs|cjs|ts|tsx|jsx|css|scss|py|go|rb|java|kt|swift|c|h|cc|cpp|hpp|md|html|toml|lock|map|svg|png|xml|proto|wasm)$",
    )
});

/// How many secrets a run's output held, under which rules and allowlist.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Found {
    pub rules: String,
    pub count: u64,
}

impl Found {
    pub fn new(rules: &str) -> Self {
        Self {
            rules: rules.to_owned(),
            count: 0,
        }
    }
}

enum KeySource {
    #[cfg(test)]
    Fixed(Option<[u8; 32]>),
    File(PathBuf),
}

/// Compiled allowlist and the project key that makes marker hashes unguessable.
pub struct Redactor {
    allow: Vec<Regex>,
    fingerprint: String,
    source: KeySource,
    key: OnceLock<Option<[u8; 32]>>,
}

impl Redactor {
    fn build(allow: &[String], source: KeySource) -> Result<Self> {
        let mut compiled = Vec::with_capacity(allow.len());
        let mut fingerprint = Sha256::new();
        fingerprint.update(RULES_VERSION);
        for pattern in allow {
            let re = Regex::new(pattern).map_err(|error| {
                anyhow!(".justless.toml: redact_allow: invalid pattern '{pattern}': {error}")
            })?;
            ensure!(
                !re.is_match(b""),
                ".justless.toml: redact_allow: pattern '{pattern}' matches empty text"
            );
            compiled.push(re);
            fingerprint.update(pattern);
            fingerprint.update([0]);
        }
        let digest = fingerprint.finalize();
        Ok(Self {
            allow: compiled,
            fingerprint: format!(
                "r{RULES_VERSION}-{:02x}{:02x}{:02x}{:02x}",
                digest[0], digest[1], digest[2], digest[3]
            ),
            source,
            key: OnceLock::new(),
        })
    }

    /// Identifies the rules and allowlist, so a clean archive is known to stay clean.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Redacts a whole slice, borrowing it when nothing was found.
    pub fn bytes<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        // Zero-allocation fast path: inspect only lines that may hold a secret, in
        // place. Allocate an output buffer and hand off to `Engine` only when a
        // line actually redacts a secret, opens or closes a PEM block, or exceeds
        // WINDOW.
        let mut pos = 0;
        let handoff = loop {
            let Some(offset) = next_candidate(&input[pos..]) else {
                break None;
            };
            let line_start = pos + offset;
            let end = line_start + line_end(&input[line_start..]);
            if end - line_start >= WINDOW {
                break Some(line_start);
            }
            let line = &input[line_start..end];
            let body = &line[..content_len(line)];
            let stripped = without_colors(body);
            if has_accepted_hit(self, &stripped) || pem_opens_plain(&stripped).is_some() {
                break Some(line_start);
            }
            // A footer can end key body lines printed without their header.
            if pem_footer(&stripped).is_some() {
                break Some(tail_start(input, line_start));
            }
            pos = end;
            if pos >= input.len() {
                break None;
            }
        };
        let Some(start) = handoff else {
            return Cow::Borrowed(input);
        };
        let mut engine = Engine::new(self, WINDOW, HOLD);
        let mut output = Vec::with_capacity(input.len() + 64);
        output.extend_from_slice(&input[..start]);
        for chunk in input[start..].chunks(READ_SIZE) {
            engine.feed(chunk, &mut output);
        }
        engine.finish(&mut output);
        if engine.count == 0 {
            Cow::Borrowed(input)
        } else {
            Cow::Owned(output)
        }
    }

    /// Whether redacting `input` gives exactly `expected`. Reading stops as soon as
    /// the redacted text differs, so a large stream costs little.
    pub fn matches(&self, input: impl Read, expected: &[u8]) -> io::Result<bool> {
        let mut reader = Reader::new(input, Some(self));
        let mut at = 0;
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                return Ok(at == expected.len());
            }
            let length = chunk.len();
            if expected.get(at..at + length) != Some(chunk) {
                return Ok(false);
            }
            at += length;
            reader.consume(length);
        }
    }

    pub fn text<'a>(&self, input: &'a str) -> Cow<'a, str> {
        match self.bytes(input.as_bytes()) {
            Cow::Borrowed(_) => Cow::Borrowed(input),
            Cow::Owned(bytes) => Cow::Owned(
                String::from_utf8(bytes)
                    .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            ),
        }
    }

    /// Checks shared by every rule: markers, placeholders and the allowlist.
    fn shared(&self, value: &[u8]) -> bool {
        !value.starts_with(b"[redacted:")
            && !PLACEHOLDER.is_match(value)
            && !self.allow.iter().any(|allow| allow.is_match(value))
    }

    fn accepts(&self, check: Check, value: &[u8], context: Context) -> bool {
        self.shared(value)
            && match check {
                Check::None => true,
                Check::Entropy(minimum) => entropy(value) >= minimum,
                Check::Generic(minimum) => generic(value, minimum, context),
                Check::PemBody => base64_bytes(value) >= 32,
                Check::PemBase64 => {
                    let start = decode_base64(&value[..value.len().min(64)]);
                    start.windows(11).any(|w| w == b"PRIVATE KEY")
                }
            }
    }

    fn key(&self) -> Option<&[u8; 32]> {
        self.key
            .get_or_init(|| match &self.source {
                #[cfg(test)]
                KeySource::Fixed(key) => *key,
                KeySource::File(path) => {
                    let key = load_key(path);
                    if key.is_none() {
                        note(&KEY_NOTE, || {
                            "no readable .justless/redact.key; markers omit their hash".into()
                        });
                    }
                    key
                }
            })
            .as_ref()
    }

    /// A hasher already holding the key, or `None` when markers omit their hash.
    fn seeded(&self) -> Option<Sha256> {
        self.key().map(|key| {
            let mut hasher = Sha256::new();
            hasher.update(key);
            hasher.update([0]);
            hasher
        })
    }

    fn marker(&self, kind: &str, secret: &[u8]) -> Vec<u8> {
        finish_marker(
            kind,
            self.seeded().map(|mut hasher| {
                hasher.update(secret);
                hasher
            }),
        )
    }
}

fn finish_marker(kind: &str, hasher: Option<Sha256>) -> Vec<u8> {
    match hasher {
        Some(hasher) => {
            let digest = hasher.finalize();
            format!("[redacted:{kind}:{:02x}{:02x}]", digest[0], digest[1]).into_bytes()
        }
        None => format!("[redacted:{kind}]").into_bytes(),
    }
}

fn entropy(value: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for &byte in value {
        counts[usize::from(byte)] += 1;
    }
    let total = value.len() as f64;
    counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / total;
            -p * p.log2()
        })
        .sum()
}

/// What surrounds a value matched after a keyword.
#[derive(Clone, Copy)]
struct Context<'a> {
    /// The value follows an opening quote, so it is a string rather than code.
    quoted: bool,
    /// The separator was a bare `:`, as in a type annotation.
    colon: bool,
    /// The value before closing punctuation was trimmed from it.
    untrimmed: &'a [u8],
}

/// A value after a keyword: high entropy with a letter and a digit, two symbols such
/// as `@` or `$` as in a generated password, or a long run of mixed-case letters that
/// is not CamelCase, and not code, a template, a checksum, a URL, a path or a name.
/// A key with a short prefix, such as `sk-live-` and such a run, is not a name.
fn generic(value: &[u8], minimum: f64, context: Context) -> bool {
    let symbols = value
        .iter()
        .filter(|byte| b"!@#$%^*?~+=|".contains(byte))
        .count();
    let entropy = entropy(value);
    let random_letters = || {
        value.len() >= 20
            && entropy >= 4.0
            && value.iter().any(u8::is_ascii_uppercase)
            && value.iter().any(u8::is_ascii_lowercase)
            && !value
                .split(|byte| !byte.is_ascii_alphanumeric())
                .all(word_like)
    };
    value.len() >= 12
        && entropy >= minimum
        && value.iter().any(u8::is_ascii_alphabetic)
        && (symbols >= 2 || value.iter().any(u8::is_ascii_digit) || random_letters())
        // `token::Kind` is a path, not `token: :Kind`.
        && !(context.colon && !context.quoted && value.starts_with(b":"))
        && !value.windows(3).any(|window| window == b"://")
        && !DIGEST.is_match(value)
        // A public 20-byte account address such as a token contract's; private keys
        // are 32 bytes.
        && !(value.len() == 42
            && value.starts_with(b"0x")
            && value[2..].iter().all(u8::is_ascii_hexdigit))
        // A key such as `sk-beta-z…` holds `a-z` but no template.
        && (key_prefixed(value)
            || !TEMPLATE.is_match(value) && !TEMPLATE.is_match(context.untrimmed))
        && !path_shaped(value)
        && (!identifier_chain(value) || key_prefixed(value))
        && (context.quoted || !CODE.is_match(context.untrimmed) && !CODE.is_match(value))
        && !(context.colon && !context.quoted && type_name(value))
}

/// A key with a prefix of short lowercase words joined by `-` or `_`, such as
/// `sk-live-`, then at least 20 mixed-case letters and digits that are not CamelCase
/// and have the entropy of random text. Code joins names with `.`, `::` or `->`.
fn key_prefixed(value: &[u8]) -> bool {
    let mut parts = value.split(|byte| matches!(byte, b'-' | b'_'));
    let Some(key) = parts.next_back() else {
        return false;
    };
    let mut prefix = 0;
    for part in parts {
        if part.is_empty() || part.len() > 8 || !part.iter().all(u8::is_ascii_lowercase) {
            return false;
        }
        prefix += 1;
    }
    prefix > 0
        && key.len() >= 20
        && key.iter().all(u8::is_ascii_alphanumeric)
        && key.iter().any(u8::is_ascii_uppercase)
        && key.iter().any(u8::is_ascii_lowercase)
        && entropy(key) >= 4.0
        && !word_like(key)
}

/// A path such as `config/secrets/prod-2024`, `~/keys/ci_ed25519.pem` or
/// `/Users/Me/MyProject`: it has a slash and no `+`, and every part between `/ . _ -`
/// is a lowercase, uppercase or capitalised word with digits. A random base64 value
/// with a slash has a long mixed-case part, so it is still treated as a secret.
fn path_shaped(value: &[u8]) -> bool {
    value.contains(&b'/')
        && !value.contains(&b'+')
        && value.split(|byte| b"/._-~@:".contains(byte)).all(word_like)
}

fn word_like(part: &[u8]) -> bool {
    if !part.iter().all(u8::is_ascii_alphanumeric) {
        return false;
    }
    if !part.iter().any(u8::is_ascii_uppercase) || !part.iter().any(u8::is_ascii_lowercase) {
        return true;
    }
    // CamelCase: each capital starts a word of lowercase letters, then digits.
    let mut index = part
        .iter()
        .take_while(|byte| !byte.is_ascii_uppercase())
        .count();
    while index < part.len() {
        index += 1;
        let letters = part[index..]
            .iter()
            .take_while(|byte| byte.is_ascii_lowercase())
            .count();
        if letters == 0 {
            return false;
        }
        index += letters;
        index += part[index..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
    }
    true
}

/// Identifier chains and simple expressions such as `ML_KEM_512_SHARED_SECRET_LENGTH`,
/// `child1_token.child_token`, `&p256::PRIVATE_KEY_OPS`, `s->s3.mac_secret_size` or
/// `params.secret_len*2`, where every segment is letters followed by digits.
fn identifier_chain(value: &[u8]) -> bool {
    let start = value
        .iter()
        .take_while(|byte| b"&*/".contains(byte))
        .count();
    let value = &value[start..];
    let separator = |byte: &u8| matches!(byte, b'_' | b'.' | b'-' | b':' | b'*' | b'>' | b',');
    value.iter().any(separator)
        && value.split(separator).all(|segment| {
            let letters = segment
                .iter()
                .take_while(|byte| byte.is_ascii_alphabetic())
                .count();
            segment[letters..].iter().all(u8::is_ascii_digit)
        })
}

/// A type name such as `Ed25519PrivateKey` in `private_key: Ed25519PrivateKey`:
/// capitalised and alphanumeric, naming what it holds, with at most two runs of
/// digits. Only a value after a bare `:` is checked for it, so `PASSWORD=MyPass2024`
/// is still redacted.
fn type_name(value: &[u8]) -> bool {
    // A reference such as `&X25519SharedSecret` is still a type.
    let name = value.strip_prefix(b"&").unwrap_or(value);
    let digit_runs = name
        .iter()
        .enumerate()
        .filter(|&(index, byte)| {
            byte.is_ascii_digit() && (index == 0 || !name[index - 1].is_ascii_digit())
        })
        .count();
    name.first().is_some_and(u8::is_ascii_uppercase)
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        && NAMED.is_match(name)
        && digit_runs <= 2
}

/// Hex of a checksum's length or longer, as in a checksum map.
fn hex_digest(value: &[u8]) -> bool {
    value.len() >= 32 && value.iter().all(u8::is_ascii_hexdigit)
}

/// Standard 36-byte RFC 4122 UUID (`8-4-4-4-12` ASCII hex).
fn is_uuid(value: &[u8]) -> bool {
    value.len() == 36
        && value.iter().enumerate().all(|(i, &b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Whether the keyword suffix `name` explicitly names a public identifier
/// (`token_id`, `api_key_id`, `secret_uuid`, `tokenId`, etc.).
fn is_identifier_suffix(name: &[u8]) -> bool {
    const CI_SUFFIXES: &[&[u8]] = &[b"_id", b"-id", b".id", b"_uuid", b"-uuid", b".uuid"];
    if CI_SUFFIXES.iter().any(|suffix| {
        name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    }) {
        return true;
    }
    matches!(name, b"Id" | b"ID" | b"Uuid" | b"UUID")
}

/// Whether the keyword suffix `name` explicitly names a non-secret content
/// digest/checksum/fingerprint (`token_sha256`, `secret_digest`, `key_checksum`).
fn is_digest_suffix(name: &[u8]) -> bool {
    const CI_SUFFIXES: &[&[u8]] = &[
        b"_sha256",
        b"-sha256",
        b".sha256",
        b"_sha512",
        b"-sha512",
        b".sha512",
        b"_sha384",
        b"-sha384",
        b"_sha1",
        b"-sha1",
        b"_md5",
        b"-md5",
        b"_digest",
        b"-digest",
        b".digest",
        b"_checksum",
        b"-checksum",
        b".checksum",
        b"_fingerprint",
        b"-fingerprint",
        b".fingerprint",
    ];
    if CI_SUFFIXES.iter().any(|suffix| {
        name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    }) {
        return true;
    }
    matches!(
        name,
        b"Sha256" | b"SHA256" | b"Sha512" | b"Digest" | b"Checksum" | b"Fingerprint"
    )
}

/// The keyword is part of a file name or path, such as `src/token.rs` or
/// `secrets/db_password`, as a search prints before each line.
fn file_name(hay: &[u8], start: usize, name: &[u8]) -> bool {
    let floor = start.saturating_sub(PREFIX_BYTES);
    let word = hay[floor..start]
        .iter()
        .rposition(|byte| !(byte.is_ascii_alphanumeric() || b"_.-/".contains(byte)))
        .map_or(floor, |index| floor + index + 1);
    hay[word..start].contains(&b'/') || EXTENSION.is_match(name)
}

/// The length of a leading line number such as `107:` or `12-`.
fn line_number(value: &[u8]) -> usize {
    let digits = value
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    match value.get(digits) {
        Some(b':' | b'-') if digits > 0 => digits + 1,
        _ => 0,
    }
}

/// Whether `at` falls inside a marker, such as the `password` in
/// `[redacted:url-password:1b03]`, so redacting twice changes nothing.
fn inside_marker(hay: &[u8], at: usize) -> bool {
    let floor = at.saturating_sub(40);
    hay[floor..at]
        .iter()
        .rposition(|&byte| byte == b'[' || byte == b']')
        .is_some_and(|index| hay[floor + index..].starts_with(b"[redacted:"))
}

/// Drops punctuation that ends an unquoted value rather than belonging to it: a
/// trailing comma or colon, or a bracket the value did not open.
fn trim(hay: &[u8], mut range: Range<usize>, quoted: bool) -> Range<usize> {
    const PAIRS: [(u8, u8); 4] = [(b'(', b')'), (b'[', b']'), (b'{', b'}'), (b'<', b'>')];
    // Opened minus closed, per bracket pair.
    let mut open = [0isize; 4];
    for byte in &hay[range.clone()] {
        for (index, (opener, closer)) in PAIRS.iter().enumerate() {
            open[index] += isize::from(byte == opener) - isize::from(byte == closer);
        }
    }
    while range.end > range.start {
        let last = hay[range.end - 1];
        let pair = PAIRS.iter().position(|(_, closer)| *closer == last);
        let drop = !quoted
            && match pair {
                Some(index) => open[index] < 0,
                None => b",;:.".contains(&last),
            };
        if !drop {
            break;
        }
        if let Some(index) = pair {
            open[index] += 1;
        }
        range.end -= 1;
    }
    range
}

/// Base64 bytes in a value, ignoring `\n`/`\r` escapes and RFC 1421 / RFC 4880
/// armor header lines (which contain `:`).
fn base64_bytes(value: &[u8]) -> usize {
    let mut count = 0;
    let mut seg_start = 0;
    let mut index = 0;
    let flush = |seg: &[u8], count: &mut usize| {
        if !seg.contains(&b':') {
            *count += seg
                .iter()
                .filter(|&&b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
                .count();
        }
    };
    while index < value.len() {
        if value[index] == b'\\' && matches!(value.get(index + 1), Some(b'n' | b'r')) {
            flush(&value[seg_start..index], &mut count);
            index += 2;
            seg_start = index;
            continue;
        }
        if matches!(value[index], b'\n' | b'\r') {
            flush(&value[seg_start..index], &mut count);
            index += 1;
            seg_start = index;
            continue;
        }
        index += 1;
    }
    flush(&value[seg_start..], &mut count);
    count
}

fn decode_base64(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &byte in input {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    output
}

/// The length of a line without its terminator.
fn content_len(line: &[u8]) -> usize {
    let mut end = line.len();
    if line.last() == Some(&b'\n') {
        end -= 1;
    }
    while end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    end
}

/// A private key header with nothing but string syntax after it, so the key follows
/// on the next lines. Returns the shape of the text before the header, which each
/// body line repeats when a tool prefixes lines, as `rg -n`, `git diff` or a
/// timestamped log do.
fn pem_opens(text: &[u8]) -> Option<Prefix> {
    let text = without_colors(text);
    pem_opens_plain(&text)
}

fn pem_opens_plain(text: &[u8]) -> Option<Prefix> {
    if !contains_bytes(text, b"PRIVATE KEY") || !contains_bytes(text, b"-----BEGIN") {
        return None;
    }
    let begin = PEM_BEGIN.find_iter(text).last()?;
    let tail = &text[begin.end()..];
    (!(contains_bytes(tail, b"-----END") && PEM_END.is_match(tail)) && PEM_TAIL.is_match(tail))
        .then(|| Prefix::new(&text[..begin.start()]))
}

/// Where a private key footer, such as `-----END RSA PRIVATE KEY-----`, starts.
fn pem_footer(text: &[u8]) -> Option<usize> {
    if !contains_bytes(text, b"PRIVATE KEY") || !contains_bytes(text, b"-----END") {
        return None;
    }
    PEM_END.find(text).map(|found| found.start())
}

/// Whether a line may hold a secret: a trigger in its bytes, or in its text once
/// terminal colors are removed, since `grep --color` can split a trigger.
fn prefiltered(line: &[u8]) -> bool {
    PREFILTER.is_match(line) || (line.contains(&0x1b) && PREFILTER.is_match(&without_colors(line)))
}

/// Where the first line of `data` that may hold a secret starts.
fn next_candidate(data: &[u8]) -> Option<usize> {
    let raw = PREFILTER
        .find(data)
        .map(|hit| line_start(data, hit.start()));
    // A colored line before the first trigger may hold one that colors split.
    let limit = raw.unwrap_or(data.len());
    let mut at = 0;
    while let Some(offset) = data[at..limit].iter().position(|&byte| byte == 0x1b) {
        let start = line_start(data, at + offset);
        let end = start + line_end(&data[start..]);
        if PREFILTER.is_match(&without_colors(&data[start..end])) {
            return Some(start);
        }
        at = end;
    }
    raw
}

fn without_colors(text: &[u8]) -> Cow<'_, [u8]> {
    if text.contains(&0x1b) {
        ANSI.replace_all(text, &b""[..])
    } else {
        Cow::Borrowed(text)
    }
}

#[derive(Clone, Copy)]
enum Token {
    /// A diff marker: `+`, `-` or a space.
    Diff,
    /// One or more digits, such as a line number.
    Digits,
    /// Spaces or tabs, possibly none.
    Space,
    /// `:` or `-`, which search tools use for matches and context lines.
    Separator,
    Byte(u8),
}

/// The shape of the text before a key header, such as `+`, `12:`, `id_rsa-3-`,
/// `     4\t` or `2026-11-18T10:00:00Z `. Body lines carry the same shape with their
/// own line numbers, times or diff markers.
#[derive(Default)]
struct Prefix(Vec<Token>);

impl Prefix {
    fn new(text: &[u8]) -> Self {
        if text.len() > PREFIX_BYTES {
            return Self::default();
        }
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < text.len() {
            let byte = text[index];
            let run = |test: fn(&u8) -> bool| text[index..].iter().take_while(|b| test(b)).count();
            let (token, length) = if index == 0 && (byte == b'+' || byte == b'-' || text == b" ") {
                (Token::Diff, 1)
            } else if byte.is_ascii_digit() {
                (Token::Digits, run(u8::is_ascii_digit))
            } else if byte == b' ' || byte == b'\t' {
                (Token::Space, run(|b| *b == b' ' || *b == b'\t'))
            } else if byte == b':' || byte == b'-' {
                (Token::Separator, 1)
            } else {
                (Token::Byte(byte), 1)
            };
            tokens.push(token);
            index += length;
        }
        Self(tokens)
    }

    /// The length of this shape at the start of `line`, if the line has it.
    fn find(&self, line: &[u8]) -> Option<usize> {
        let mut at = 0;
        for token in &self.0 {
            let rest = &line[at..];
            let run = |test: fn(&u8) -> bool| rest.iter().take_while(|b| test(b)).count();
            let length = match token {
                Token::Diff => usize::from(matches!(rest.first(), Some(b'+' | b'-' | b' '))),
                Token::Digits => run(u8::is_ascii_digit),
                Token::Space => {
                    at += run(|b| *b == b' ' || *b == b'\t');
                    continue;
                }
                Token::Separator => usize::from(matches!(rest.first(), Some(b':' | b'-'))),
                Token::Byte(byte) => usize::from(rest.first() == Some(byte)),
            };
            if length == 0 {
                return None;
            }
            at += length;
        }
        Some(at)
    }
}

struct Hit {
    start: usize,
    end: usize,
    secret: Range<usize>,
    rule: usize,
    ok: bool,
}

/// A secret that reached the end of a window: its bytes in the next window are part
/// of the same marker.
struct Continuation {
    kind: &'static str,
    tail: &'static [bool; 256],
    hasher: Option<Sha256>,
    last: u8,
}

/// A line buffered inside a key block.
struct PemLine {
    original: Vec<u8>,
    /// The line without terminal colors, when it had any. Ranges index this text.
    plain: Option<Vec<u8>>,
    /// Key material or an RFC 1421 header value, removed when the block is redacted.
    range: Range<usize>,
    material: bool,
}

/// A private key block being buffered, so its whole body gets one marker.
#[derive(Default)]
struct Pem {
    prefix: Prefix,
    lines: Vec<PemLine>,
    material: Vec<u8>,
    bytes: usize,
    /// Wrapped base64 of a whole key, with the width of its first line, which was
    /// already redacted and counted.
    encoded: Option<usize>,
}

impl Pem {
    fn push(&mut self, line: PemLine) {
        self.bytes += line.original.len();
        if line.material {
            let text = line.plain.as_ref().unwrap_or(&line.original);
            self.material.extend_from_slice(&text[line.range.clone()]);
        }
        self.lines.push(line);
    }

    fn full(&self, line: &[u8]) -> bool {
        self.lines.len() >= PEM_LINES || self.bytes + line.len() > PEM_BYTES
    }
}

/// Lines that may be the body of a key whose header is out of view, as `tail` or
/// `grep -A` print one. They are held until a footer shows they were, or another
/// line shows they were not.
#[derive(Default)]
struct Tail {
    lines: Vec<Vec<u8>>,
    bytes: usize,
    /// The last line was short, so it can only have been the body's last
    /// (possibly followed by one RFC 4880 `=XXXX` CRC-24 checksum line).
    closed: bool,
    /// One RFC 4880 `=XXXX` CRC-24 checksum line already closed the tail.
    crc_seen: bool,
}

impl Tail {
    fn full(&self, line: &[u8]) -> bool {
        self.lines.len() >= PEM_LINES || self.bytes + line.len() > PEM_BYTES
    }
}

/// Push-based redaction state for one stream.
struct Engine<'r> {
    redactor: &'r Redactor,
    window: usize,
    hold: usize,
    /// Bytes of the current line not yet emitted. When `context` is 1, the first byte
    /// was emitted and is kept so `\b` sees the byte before a window.
    line: Vec<u8>,
    context: usize,
    /// Part of the current line was emitted by an earlier window.
    partial: bool,
    continuation: Option<Continuation>,
    pem: Option<Pem>,
    tail: Tail,
    /// Markers the last `redact` call wrote: where in its output, the rule, and the
    /// secret's range in its input.
    spans: Vec<(Range<usize>, usize, Range<usize>)>,
    count: u64,
}

impl<'r> Engine<'r> {
    fn new(redactor: &'r Redactor, window: usize, hold: usize) -> Self {
        LazyLock::force(&PREFILTER);
        debug_assert!(hold < window);
        Self {
            redactor,
            window,
            hold,
            line: Vec::new(),
            context: 0,
            partial: false,
            continuation: None,
            pem: None,
            tail: Tail::default(),
            spans: Vec::new(),
            count: 0,
        }
    }

    fn feed(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        if !self.line.is_empty() || self.continuation.is_some() {
            match data.iter().position(|&byte| byte == b'\n') {
                None => return self.extend_line(data, out),
                Some(newline) => {
                    self.extend_line(&data[..=newline], out);
                    self.end_line(out);
                    data = &data[newline + 1..];
                }
            }
        }
        match data.iter().rposition(|&byte| byte == b'\n') {
            None => self.extend_line(data, out),
            Some(newline) => {
                self.block(&data[..=newline], out);
                self.extend_line(&data[newline + 1..], out);
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if self.continuation.is_some() {
            self.close_continuation(out);
        }
        if !self.line.is_empty() {
            self.end_line(out);
        }
        self.flush_tail(out);
        self.flush_pem(out);
    }

    /// Complete lines. Lines before the first that may hold a secret pass untouched.
    fn block(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        while !data.is_empty() {
            if self.pem.is_none() {
                let start = next_candidate(data).unwrap_or(data.len());
                self.plain_lines(&data[..start], out);
                data = &data[start..];
                if data.is_empty() {
                    return;
                }
            }
            let end = line_end(data);
            self.process_line(&data[..end], out);
            data = &data[end..];
        }
    }

    /// Complete lines without a trigger. Each line that cannot be key body ends any
    /// held lines and passes unchanged, so only the lines after the last such line
    /// need a look: they may be the body of a key whose footer comes next.
    fn plain_lines(&mut self, lines: &[u8], out: &mut Vec<u8>) {
        let mut body = lines.len();
        while body > 0 {
            let start = line_start(lines, body - 1);
            let line = &lines[start..body];
            if tail_material(&without_colors(&line[..content_len(line)])).is_none() {
                break;
            }
            body = start;
        }
        if body > 0 {
            self.flush_tail(out);
            if self.pem.is_some() {
                // A held line opened a key block, which these lines may continue.
                body = 0;
            } else {
                out.extend_from_slice(&lines[..body]);
            }
        }
        let mut rest = &lines[body..];
        while !rest.is_empty() {
            let end = line_end(rest);
            self.process_line(&rest[..end], out);
            rest = &rest[end..];
        }
    }

    /// Appends bytes of an unfinished line, redacting full windows as they fill.
    fn extend_line(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        loop {
            if let Some(continuation) = self.continuation.as_mut() {
                let run = data
                    .iter()
                    .take_while(|&&byte| continuation.tail[usize::from(byte)])
                    .count();
                if let Some(hasher) = continuation.hasher.as_mut() {
                    hasher.update(&data[..run]);
                }
                if run > 0 {
                    continuation.last = data[run - 1];
                }
                data = &data[run..];
                if data.is_empty() {
                    return;
                }
                self.close_continuation(out);
            }
            let pending = self.line.len() - self.context;
            let (now, later) = data.split_at(data.len().min(self.window - pending));
            // Grow by doubling but never past one window, so memory stays bounded.
            let needed = self.line.len() + now.len();
            if needed > self.line.capacity() {
                let target = (needed * 2).min(self.context + self.window).max(needed);
                self.line.reserve_exact(target - self.line.len());
            }
            self.line.extend_from_slice(now);
            if self.line.len() - self.context < self.window {
                return;
            }
            data = later;
            self.window_line(out);
        }
    }

    fn close_continuation(&mut self, out: &mut Vec<u8>) {
        let continuation = self.continuation.take().expect("continuation");
        out.extend_from_slice(&finish_marker(continuation.kind, continuation.hasher));
        self.line.clear();
        self.line.push(continuation.last);
        self.context = 1;
    }

    /// Redacts a full window of a long line and keeps `hold` bytes for the next one.
    fn window_line(&mut self, out: &mut Vec<u8>) {
        // A line this long is never part of a key block.
        self.flush_tail(out);
        self.flush_pem(out);
        let mut line = std::mem::take(&mut self.line);
        let (emitted, continuation) = self.redact(&line, self.context, Some(self.hold), out);
        self.partial = true;
        if let Some(continuation) = continuation {
            self.continuation = Some(continuation);
            line.clear();
            self.context = 0;
        } else {
            line.drain(..emitted - 1);
            self.context = 1;
        }
        self.line = line;
    }

    /// The current line is complete, with its terminator unless the stream ended.
    fn end_line(&mut self, out: &mut Vec<u8>) {
        let line = std::mem::take(&mut self.line);
        if self.partial {
            let end = content_len(&line).max(self.context);
            let start = out.len();
            self.redact(&line[..end], self.context, None, out);
            if let Some(prefix) = pem_opens(&out[start..]) {
                self.pem = Some(Pem {
                    prefix,
                    ..Pem::default()
                });
            }
            out.extend_from_slice(&line[end..]);
        } else {
            self.process_line(&line, out);
        }
        self.partial = false;
        self.context = 0;
        self.line = line;
        self.line.clear();
    }

    fn process_line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        if self.pem.is_some() && self.pem_line(line, out) {
            return;
        }
        // A line that ended a block, as one past its size limit does, may still
        // be body before a footer.
        if self.pem.is_none() && self.tail_line(line, out) {
            return;
        }
        // Held lines it ended may have opened a block this line belongs to.
        self.dispatch(line, out);
    }

    /// A line no tail holds: inside a key block, one that may hold a secret, or text.
    fn dispatch(&mut self, line: &[u8], out: &mut Vec<u8>) {
        if self.pem.is_some() && self.pem_line(line, out) {
            return;
        }
        self.scan_line(line, out);
    }

    fn scan_line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        if prefiltered(line) {
            self.candidate(line, out);
        } else {
            out.extend_from_slice(line);
        }
    }

    /// Holds a line that may be key body, or ends held lines with the footer that
    /// shows they were. Returns whether the line was taken.
    fn tail_line(&mut self, line: &[u8], out: &mut Vec<u8>) -> bool {
        let body = &line[..content_len(line)];
        let text = without_colors(body);
        if !self.tail.lines.is_empty()
            && let Some(footer) = pem_footer(&text)
        {
            self.close_tail(line, &text, footer, out);
            return true;
        }
        let length = tail_material(&text).unwrap_or(0);
        let is_crc = length == 5 && tail_is_pgp_crc24(&text);
        let continues = length > 0
            && !self.tail.lines.is_empty()
            && !self.tail.full(line)
            && (!self.tail.closed || (is_crc && !self.tail.crc_seen));
        if !continues {
            self.flush_tail(out);
            // A short line can end a body but starts none, and a held line may have
            // opened a key block that this line belongs to.
            if length < 16 || self.pem.is_some() {
                return false;
            }
        }
        self.tail.bytes += line.len();
        if is_crc && self.tail.closed {
            self.tail.crc_seen = true;
        }
        self.tail.closed = length < 16;
        self.tail.lines.push(line.to_vec());
        true
    }

    /// Passes held lines on as if they had never been held.
    fn flush_tail(&mut self, out: &mut Vec<u8>) {
        if self.tail.lines.is_empty() {
            return;
        }
        for line in std::mem::take(&mut self.tail).lines {
            self.dispatch(&line, out);
        }
    }

    /// A private key footer after held lines. The base64 lines right before it, with
    /// the footer's prefix, are the end of a key whose header is out of view: they
    /// get one marker, as a whole block does.
    fn close_tail(&mut self, line: &[u8], text: &[u8], footer: usize, out: &mut Vec<u8>) {
        let held = std::mem::take(&mut self.tail).lines;
        let prefix = Prefix::new(&text[..footer]);
        let mut body = Vec::new();
        let mut crc_tail = false;
        for (index, held_line) in held.iter().enumerate().rev() {
            let content = &held_line[..content_len(held_line)];
            let plain = without_colors(content);
            let found = prefix
                .find(&plain)
                .and_then(|start| {
                    pem_body(&plain[start..])
                        .map(|(range, m)| (range.start + start..range.end + start, m))
                })
                .or_else(|| pem_body(&plain));
            // Wrapped base64 is as wide on every line but the last (and an optional
            // trailing RFC 4880 `=XXXX` CRC-24 checksum line).
            let Some((range, true)) = found else { break };
            if index + 1 == held.len() && is_pgp_crc24_slice(&plain[range.clone()]) {
                crc_tail = true;
            } else if range.len() < 16
                && index + 1 < held.len()
                && !(crc_tail && index + 2 == held.len())
            {
                break;
            }
            let plain = matches!(plain, Cow::Owned(_))
                .then(|| [&plain[..], &held_line[content.len()..]].concat());
            body.push((index, range, plain));
        }
        let first = body.last().map_or(held.len(), |(index, _, _)| *index);
        let mut held = held.into_iter();
        for held_line in held.by_ref().take(first) {
            self.dispatch(&held_line, out);
        }
        let mut pem = Pem {
            prefix,
            ..Pem::default()
        };
        for ((_, range, plain), original) in body.into_iter().rev().zip(held) {
            pem.push(PemLine {
                original,
                plain,
                range,
                material: true,
            });
        }
        if self.pem.is_some() || pem.material.is_empty() || !self.redactor.shared(&pem.material) {
            // Not a key after all: the lines pass as if they had never been held.
            for held_line in pem.lines {
                self.dispatch(&held_line.original, out);
            }
            self.dispatch(line, out);
            return;
        }
        pem.push(PemLine {
            original: line.to_vec(),
            plain: None,
            range: 0..0,
            material: false,
        });
        self.pem = Some(pem);
        self.flush_pem(out);
    }

    /// A whole line the prefilter hit.
    fn candidate(&mut self, line: &[u8], out: &mut Vec<u8>) {
        let (body, terminator) = line.split_at(content_len(line));
        let start = out.len();
        let stripped;
        let hay = if body.contains(&0x1b) {
            // Colors can split a keyword from its value. Match without them, and keep
            // the original bytes unless something was redacted.
            stripped = ANSI.replace_all(body, &b""[..]);
            if has_accepted_hit(self.redactor, &stripped) {
                let before = self.count;
                let mut redacted = Vec::with_capacity(stripped.len());
                self.redact_inner(&stripped, 0, None, true, &mut redacted);
                if self.count > before {
                    out.extend_from_slice(&redacted);
                    &stripped[..]
                } else {
                    out.extend_from_slice(body);
                    body
                }
            } else {
                self.spans.clear();
                out.extend_from_slice(body);
                body
            }
        } else {
            self.redact_inner(body, 0, None, true, out);
            body
        };
        if let Some(prefix) = pem_opens(&out[start..]) {
            self.pem = Some(Pem {
                prefix,
                ..Pem::default()
            });
        } else if let Some((marker, secret)) =
            self.spans.iter().find_map(|(marker, rule, secret)| {
                // Base64 of a whole key that `base64` or `openssl base64` wrapped: the
                // next lines hold the rest of it.
                (matches!(SPECS[*rule].check, Check::PemBase64)
                    && secret.len() <= WRAP_WIDTH
                    && hay[secret.end..].iter().all(u8::is_ascii_whitespace))
                .then(|| (marker.clone(), hay[secret.clone()].to_vec()))
            })
        {
            let mut first = out.split_off(start);
            let prefix = Prefix::new(&first[..marker.start]);
            first.extend_from_slice(terminator);
            self.pem = Some(Pem {
                prefix,
                bytes: first.len(),
                lines: vec![PemLine {
                    original: first,
                    plain: None,
                    range: marker,
                    material: true,
                }],
                encoded: Some(secret.len()),
                material: secret,
            });
            return;
        }
        out.extend_from_slice(terminator);
    }

    /// Buffers a line inside a key block. Returns false when the line ends the block
    /// without belonging to it.
    fn pem_line(&mut self, line: &[u8], out: &mut Vec<u8>) -> bool {
        let pem = self.pem.as_ref().expect("key block");
        let body = &line[..content_len(line)];
        let text = without_colors(body);
        let plain =
            matches!(text, Cow::Owned(_)).then(|| [&text[..], &line[body.len()..]].concat());
        if pem.encoded.is_some() {
            return self.encoded_line(line, &text, plain, out);
        }
        if pem_footer(&text).is_some() {
            let line = PemLine {
                original: line.to_vec(),
                plain: None,
                range: 0..0,
                material: false,
            };
            self.pem.as_mut().expect("key block").push(line);
            self.flush_pem(out);
            return true;
        }
        let found = (!pem.full(line))
            .then(|| {
                // Prefer the header's prefix, such as `12-` or `+`; string syntax and
                // indentation are part of the body pattern.
                pem.prefix
                    .find(&text)
                    .and_then(|start| {
                        pem_body(&text[start..])
                            .map(|(range, m)| (range.start + start..range.end + start, m))
                    })
                    .or_else(|| pem_body(&text))
            })
            .flatten();
        let Some((range, material)) = found else {
            self.flush_pem(out);
            return false;
        };
        if material && pem.material.is_empty() && range.len() < 16 {
            self.flush_pem(out);
            return false;
        }
        let line = PemLine {
            original: line.to_vec(),
            plain,
            range,
            material,
        };
        self.pem.as_mut().expect("key block").push(line);
        true
    }

    /// Buffers a line of wrapped base64 after the first. Lines as wide as the first
    /// continue the block; a shorter line ends it when the decoded text then ends a key.
    fn encoded_line(
        &mut self,
        line: &[u8],
        text: &[u8],
        plain: Option<Vec<u8>>,
        out: &mut Vec<u8>,
    ) -> bool {
        let pem = self.pem.as_ref().expect("key block");
        let width = pem.encoded.expect("encoded block");
        let found = pem
            .prefix
            .find(text)
            .and_then(|start| {
                encoded_body(&text[start..]).map(|range| range.start + start..range.end + start)
            })
            .or_else(|| encoded_body(text))
            .filter(|range| range.len() <= width && !pem.full(line));
        let last = found.as_ref().is_some_and(|range| range.len() < width);
        let accepted = found.filter(|range| {
            !last || {
                let mut material = pem.material.clone();
                material.extend_from_slice(&text[range.clone()]);
                material.len().is_multiple_of(4) && ends_key(&material)
            }
        });
        let Some(range) = accepted else {
            self.flush_pem(out);
            return false;
        };
        let line = PemLine {
            original: line.to_vec(),
            plain,
            range,
            material: true,
        };
        self.pem.as_mut().expect("key block").push(line);
        if last {
            self.flush_pem(out);
        }
        true
    }

    /// Emits a buffered key block: the first material line becomes one marker, the
    /// other material and header values are removed, and every line break stays.
    fn flush_pem(&mut self, out: &mut Vec<u8>) {
        let Some(pem) = self.pem.take() else {
            return;
        };
        let encoded = pem.encoded.is_some();
        if !encoded && (pem.material.is_empty() || !self.redactor.shared(&pem.material)) {
            for line in pem.lines {
                out.extend_from_slice(&line.original);
            }
            return;
        }
        // The first line of encoded base64 was already counted when it was redacted.
        if !encoded {
            self.count += 1;
        }
        let mut marker = Some(self.redactor.marker("private-key", &pem.material));
        for line in pem.lines {
            let text = match &line.plain {
                Some(plain) if !line.range.is_empty() => plain,
                _ => &line.original,
            };
            out.extend_from_slice(&text[..line.range.start]);
            if line.material
                && let Some(marker) = marker.take()
            {
                out.extend_from_slice(&marker);
            }
            out.extend_from_slice(&text[line.range.end..]);
        }
    }

    /// Redacts `hay[from..]` into `out`. With `hold`, the last `hold` bytes are kept
    /// back for the next window unless a match that starts earlier runs into them.
    /// Returns where emission stopped and, when a secret reaches the end of the
    /// window, its continuation.
    fn redact(
        &mut self,
        hay: &[u8],
        from: usize,
        hold: Option<usize>,
        out: &mut Vec<u8>,
    ) -> (usize, Option<Continuation>) {
        self.redact_inner(hay, from, hold, false, out)
    }

    fn redact_inner(
        &mut self,
        hay: &[u8],
        from: usize,
        hold: Option<usize>,
        prefiltered: bool,
        out: &mut Vec<u8>,
    ) -> (usize, Option<Continuation>) {
        let end = hay.len();
        let hits = if from < end && (prefiltered || PREFILTER.is_match_at(hay, from)) {
            hits(self.redactor, hay, from, hold.is_some())
        } else {
            Vec::new()
        };
        let mut emit = hold.map_or(end, |hold| end.saturating_sub(hold).max(from));
        if hold.is_some() && !hits.is_empty() {
            // A match that straddles the cut moves it, so nothing is applied twice.
            while let Some(next) = hits
                .iter()
                .filter(|hit| hit.start < emit && hit.end > emit && hit.end < end)
                .map(|hit| hit.end)
                .max()
            {
                emit = next;
            }
        }
        let mut spans = resolve(&hits, emit);
        let mut continuation = None;
        if hold.is_some() && spans.iter().any(|(secret, _)| secret.end == end) {
            // A value longer than the hold runs on into the next window.
            emit = end;
            spans = resolve(&hits, end);
            if let Some((secret, rule_idx)) = spans.iter().find(|(secret, _)| secret.end == end) {
                let rule = rule(*rule_idx);
                continuation = Some(Continuation {
                    kind: rule.kind,
                    tail: &rule.tail,
                    hasher: self.redactor.seeded().map(|mut hasher| {
                        hasher.update(&hay[secret.clone()]);
                        hasher
                    }),
                    last: hay[end - 1],
                });
            }
        }
        // A secret that ends before its match, as in `user:pw@` at the window's end,
        // is emitted whole rather than cut.
        if let Some((secret, _)) = spans.last() {
            emit = emit.max(secret.end);
        }
        let base = out.len();
        self.spans.clear();
        let mut at = from;
        for (secret, rule_idx) in spans {
            out.extend_from_slice(&hay[at..secret.start]);
            if secret.end != end || continuation.is_none() {
                let kind = SPECS[rule_idx].kind;
                let start = out.len() - base;
                out.extend_from_slice(&self.redactor.marker(kind, &hay[secret.clone()]));
                self.spans
                    .push((start..out.len() - base, rule_idx, secret.clone()));
            }
            self.count += 1;
            at = secret.end;
        }
        out.extend_from_slice(&hay[at..emit]);
        (emit, continuation)
    }
}

/// The length of the base64 that ends `text`, when a key body line could hold it.
fn tail_material(text: &[u8]) -> Option<usize> {
    let length = TAIL_BODY.captures(text)?.get(1)?.len();
    (length <= PEM_LINE_BYTES).then_some(length)
}

/// Whether `value` is an RFC 4880 PGP ASCII-armor CRC-24 checksum (`=XXXX`).
fn is_pgp_crc24_slice(value: &[u8]) -> bool {
    value.len() == 5
        && value[0] == b'='
        && value[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}

fn tail_is_pgp_crc24(text: &[u8]) -> bool {
    TAIL_BODY
        .captures(text)
        .and_then(|c| c.get(1))
        .is_some_and(|m| is_pgp_crc24_slice(m.as_bytes()))
}

/// Where the lines before a key footer that could be the key's body start, so a
/// redaction begins where `Engine` would start holding them.
fn tail_start(input: &[u8], mut start: usize) -> usize {
    while start > 0 {
        let previous = line_start(input, start - 1);
        let line = &input[previous..start];
        if tail_material(&without_colors(&line[..content_len(line)])).is_none() {
            break;
        }
        start = previous;
    }
    start
}

/// The material or header range of a key body line, and whether it is material.
fn pem_body(text: &[u8]) -> Option<(Range<usize>, bool)> {
    let captures = PEM_BODY.captures(text)?;
    let range = captures.get(2).expect("material group").range();
    let value = &text[range.clone()];
    let material = !value.is_empty() && !value.contains(&b':');
    (!material || value.len() <= PEM_LINE_BYTES).then_some((range, material))
}

/// The base64 of a line of wrapped base64.
fn encoded_body(text: &[u8]) -> Option<Range<usize>> {
    Some(
        ENCODED_LINE
            .captures(text)?
            .get(1)
            .expect("base64 group")
            .range(),
    )
}

/// Whether complete base64 decodes to text ending in a PEM footer's dashes.
fn ends_key(material: &[u8]) -> bool {
    let decoded = decode_base64(&material[material.len().saturating_sub(64)..]);
    let end = decoded
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(0, |index| index + 1);
    decoded[..end].ends_with(b"-----")
}

/// The start of the line holding `data[at]`.
fn line_start(data: &[u8], at: usize) -> usize {
    data[..at]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1)
}

fn line_end(data: &[u8]) -> usize {
    data.iter()
        .position(|&byte| byte == b'\n')
        .map_or(data.len(), |index| index + 1)
}

/// Whether `start` begins a URL or form query parameter name following `?`, `&`
/// (never `&&`), or URL-encoded `%3F` / `%26` (allowing a prefix such as `access_`
/// in `?access_token=…`).
fn is_query_param(hay: &[u8], start: usize) -> bool {
    let floor = start.saturating_sub(64);
    let mut i = start;
    while i > floor {
        if i >= 3
            && hay[i - 3] == b'%'
            && (hay[i - 3..i].eq_ignore_ascii_case(b"%3f") || &hay[i - 3..i] == b"%26")
        {
            return true;
        }
        let byte = hay[i - 1];
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            i -= 1;
        } else {
            break;
        }
    }
    i > 0
        && match hay[i - 1] {
            b'?' => true,
            b'&' => i == 1 || hay[i - 2] != b'&',
            _ => false,
        }
}

/// First query-parameter terminator in `slice`: `&`, `#`, or URL-encoded `%26` / `%23`.
fn query_param_cut(slice: &[u8]) -> Option<usize> {
    for i in 0..slice.len() {
        match slice[i] {
            b'&' | b'#' => return Some(i),
            b'%' if i + 2 < slice.len() && matches!(&slice[i + 1..i + 3], b"26" | b"23") => {
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// Visit every rule match from `from` in rule order, stopping early when `visit`
/// returns `true`. Shared by [`hits`] and [`has_accepted_hit`] so fast-path
/// screening and full redaction stay strictly identical.
fn scan_hits(
    redactor: &Redactor,
    hay: &[u8],
    from: usize,
    open_end: bool,
    mut visit: impl FnMut(Hit) -> bool,
) {
    let mut mask = candidate_rules(&hay[from..]);
    if mask == 0 {
        return;
    }
    let mut rescan = 2 * (hay.len() - from) + 4096;
    while mask != 0 {
        let index = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        let rule = rule(index);
        let generic = matches!(rule.check, Check::Generic(_));
        let mut at = from;
        while at <= hay.len()
            && let Some(captures) = rule.re.captures_at(hay, at)
        {
            let whole = captures.get(0).expect("match");
            let found = captures.name("s").expect("secret group");
            let quoted = captures.name("q").is_some();
            let name = captures.name("n").map_or(&b""[..], |name| name.as_bytes());
            let sep = captures.name("sep").map(|sep| sep.as_bytes());
            let colon = sep == Some(b":");
            let eq = sep == Some(b"=") || sep.is_some_and(|s| s.eq_ignore_ascii_case(b"%3d"));
            let mut start = found.start();
            let mut found_end = found.end();
            let mut hit_end = whole.end();
            if generic && colon && !quoted && file_name(hay, whole.start(), name) {
                // After a file name, as in `src/token.rs:107:` from a search, the value
                // is the line's text, so its line number is not part of it.
                start += line_number(&hay[start..found_end]);
            } else if generic
                && eq
                && !quoted
                && is_query_param(hay, whole.start())
                && let Some(cut) = query_param_cut(&hay[start..found_end])
            {
                // In a URL query string (`?key=VALUE&limit=50`, `?key=VALUE#frag`, or
                // URL-encoded `%3Fkey%3DVALUE%26limit%3D50`), stop before the next
                // delimiter so trailing non-secret params/fragments stay visible and
                // subsequent secret params are matched separately.
                found_end = start + cut;
                hit_end = found_end;
            }
            // Drop trailing sentence-ending `.` from un-trimmed Authorization header values.
            let mut auth_short = false;
            if !generic && rule.kind == "authorization" && !(open_end && found_end == hay.len()) {
                while found_end > start && hay[found_end - 1] == b'.' {
                    found_end -= 1;
                }
                hit_end = hit_end.min(found_end);
                auth_short = found_end - start < 8;
            }
            let secret = if generic && !(open_end && found_end == hay.len()) {
                trim(hay, start..found_end, quoted)
            } else {
                start..found_end
            };
            let context = Context {
                quoted,
                colon,
                untrimmed: &hay[start..found_end],
            };
            let value = &hay[secret.clone()];
            // An `x` group marks a match to leave alone, such as an image digest.
            let ok = !auth_short
                && captures.name("x").is_none()
                && redactor.accepts(rule.check, value, context)
                && !inside_marker(hay, whole.start())
                && !inside_marker(hay, secret.start)
                // A checksum after a source file name or explicit digest/checksum
                // field, or an RFC 4122 UUID in an explicit `*_id`/`*_uuid` field.
                && !(generic
                    && hex_digest(value)
                    && (SOURCE_FILE.is_match(name) || is_digest_suffix(name)))
                && !(generic && is_uuid(value) && is_identifier_suffix(name));
            if visit(Hit {
                start: whole.start(),
                end: hit_end,
                secret,
                rule: index,
                ok,
            }) {
                return;
            }
            // A rejected value can hold another assignment, as in
            // `token_url=https://h/?token=…`, so look inside it, within a budget
            // that keeps a long run of keywords linear.
            let span_len = found_end.saturating_sub(found.start());
            let next = if generic && !ok && span_len <= rescan {
                rescan -= span_len;
                found.start()
            } else {
                hit_end
            };
            at = next.max(whole.start() + 1);
        }
    }
}

/// Whether `hay` holds at least one accepted secret match (zero `Vec` allocation).
fn has_accepted_hit(redactor: &Redactor, hay: &[u8]) -> bool {
    let mut found = false;
    scan_hits(redactor, hay, 0, false, |hit| {
        if hit.ok {
            found = true;
            true
        } else {
            false
        }
    });
    found
}

/// Every rule match from `from`, accepted or not, in rule order. With `open_end`, the
/// line goes on past `hay`, so a value that reaches its end is kept whole.
fn hits(redactor: &Redactor, hay: &[u8], from: usize, open_end: bool) -> Vec<Hit> {
    let mut hits = Vec::new();
    scan_hits(redactor, hay, from, open_end, |hit| {
        hits.push(hit);
        false
    });
    hits
}

/// Accepted secrets of matches that start before `limit`. On overlap the earlier rule
/// wins, so a key a specific rule found keeps its exact bounds. Values found after a
/// keyword end where a guess puts them, so those merge instead: a key inside a flag's
/// value, as in `--password VALUE,token=KEY`, never leaves the rest of the value
/// visible. A merged secret takes the rule of the one that reaches furthest, the
/// earlier rule on a tie.
fn resolve(hits: &[Hit], limit: usize) -> Vec<(Range<usize>, usize)> {
    let mut accepted = hits.iter().filter(|hit| hit.ok && hit.start < limit);
    let Some(first) = accepted.next() else {
        return Vec::new();
    };
    let Some(second) = accepted.next() else {
        return vec![(first.secret.clone(), first.rule)];
    };
    let mut taken: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    taken.insert(first.secret.start, (first.secret.end, first.rule));
    let guessed = |rule: usize| matches!(SPECS[rule].check, Check::Generic(_));
    for hit in std::iter::once(second).chain(accepted) {
        // Taken secrets never overlap one another, so those this one overlaps are
        // the last that start before it ends.
        let overlapped: Vec<usize> = taken
            .range(..hit.secret.end)
            .rev()
            .take_while(|(_, (end, _))| *end > hit.secret.start)
            .map(|(&start, _)| start)
            .collect();
        if !overlapped.is_empty()
            && (!guessed(hit.rule) || overlapped.iter().any(|start| !guessed(taken[start].1)))
        {
            continue;
        }
        let (mut start, mut end, mut rule) = (hit.secret.start, hit.secret.end, hit.rule);
        for other in overlapped {
            let (other_end, other_rule) = taken.remove(&other).expect("taken");
            // Hits come in rule order, so a taken secret's rule is the earlier one.
            if other_end >= end {
                rule = other_rule;
            }
            start = start.min(other);
            end = end.max(other_end);
        }
        taken.insert(start, (end, rule));
    }
    taken
        .into_iter()
        .map(|(start, (end, rule))| (start..end, rule))
        .collect()
}

/// A buffered reader that redacts secrets on the way through. Without a redactor it
/// passes bytes through unchanged.
pub struct Reader<'r, R> {
    inner: R,
    engine: Option<Engine<'r>>,
    input: Vec<u8>,
    output: Vec<u8>,
    position: usize,
    length: usize,
    done: bool,
}

impl<'r, R: Read> Reader<'r, R> {
    pub fn new(inner: R, redactor: Option<&'r Redactor>) -> Self {
        Self {
            inner,
            engine: redactor.map(|redactor| Engine::new(redactor, WINDOW, HOLD)),
            input: vec![0; READ_SIZE],
            output: Vec::new(),
            position: 0,
            length: 0,
            done: false,
        }
    }

    #[cfg(test)]
    fn with_window(inner: R, redactor: &'r Redactor, window: usize, hold: usize) -> Self {
        let mut reader = Self::new(inner, Some(redactor));
        reader.engine = Some(Engine::new(redactor, window, hold));
        reader
    }

    /// Secrets redacted so far, under this redactor's rules.
    pub fn found(&self) -> Found {
        self.engine
            .as_ref()
            .map_or_else(Found::default, |engine| Found {
                rules: engine.redactor.fingerprint.clone(),
                count: engine.count,
            })
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> BufRead for Reader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.position == self.length && !self.done {
            let read = loop {
                match self.inner.read(&mut self.input) {
                    Ok(read) => break read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            };
            self.position = 0;
            match self.engine.as_mut() {
                None => {
                    self.length = read;
                    self.done = read == 0;
                }
                Some(engine) => {
                    self.output.clear();
                    if read == 0 {
                        engine.finish(&mut self.output);
                        self.done = true;
                    } else {
                        engine.feed(&self.input[..read], &mut self.output);
                    }
                    self.length = self.output.len();
                }
            }
        }
        let buffer = if self.engine.is_some() {
            &self.output
        } else {
            &self.input
        };
        Ok(&buffer[self.position..self.length])
    }

    fn consume(&mut self, amount: usize) {
        self.position = (self.position + amount).min(self.length);
    }
}

impl<R: Read> Read for Reader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

static ACTIVE: OnceLock<Option<Redactor>> = OnceLock::new();
static BYPASS: AtomicBool = AtomicBool::new(false);
static CONFIG_NOTE: AtomicBool = AtomicBool::new(false);
static KEY_NOTE: AtomicBool = AtomicBool::new(false);
/// Whether each archive is known to hold no secret under the current rules.
static CLEAN: LazyLock<Mutex<HashMap<PathBuf, bool>>> = LazyLock::new(Default::default);

fn note(flag: &AtomicBool, message: impl FnOnce() -> String) {
    if !flag.swap(true, Ordering::Relaxed) {
        eprintln!("justless: {}", message());
    }
}

/// Whether `text` holds a secret under the built-in rules, as a run would redact
/// it. Outlines use it to keep secrets out of labels they take from source text.
pub fn finds_secret(text: &str) -> bool {
    // Matching never reads the key: only markers use it.
    static BUILTIN: LazyLock<Redactor> = LazyLock::new(|| {
        Redactor::build(&[], KeySource::File(PathBuf::new())).expect("no allowlist to compile")
    });
    text.lines().any(|line| {
        let plain = without_colors(line.as_bytes());
        has_accepted_hit(&BUILTIN, &plain) || pem_opens_plain(&plain).is_some()
    })
}

/// For each of `lines`, whether it belongs to a private key block, from its
/// `BEGIN` line through its `END` line. [`finds_secret`] judges one line at a time,
/// so it flags only a key's `BEGIN` line, while a run hides the whole block.
pub fn private_key_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<bool> {
    let mut in_key = false;
    lines
        .into_iter()
        .map(|line| {
            if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
                in_key = true;
            }
            let inside = in_key;
            if in_key && line.contains("-----END") {
                in_key = false;
            }
            inside
        })
        .collect()
}

/// The redactor for a new capture. A bad configuration stops the run before the
/// command starts.
pub fn for_run(workspace: &Workspace) -> Result<Option<&'static Redactor>> {
    if let Some(active) = ACTIVE.get() {
        return Ok(active.as_ref());
    }
    let settings = workspace.settings()?;
    let redactor = if settings.redact {
        Some(Redactor::build(
            &settings.redact_allow,
            KeySource::File(workspace.state.join("redact.key")),
        )?)
    } else {
        None
    };
    Ok(ACTIVE.get_or_init(|| redactor).as_ref())
}

/// The redactor for views of earlier runs. It never fails: a configuration that
/// cannot be read falls back to the built-in rules, so redaction is never lost.
pub fn for_workspace(workspace: &Workspace) -> Option<&'static Redactor> {
    lenient(&workspace.root, &workspace.state)
}

/// The redactor for replaying one archived run, or `None` for an exact copy: after
/// `bypass`, with redaction off, or when the run was recorded clean under the
/// current rules.
pub fn for_archive(directory: &Path) -> Option<&'static Redactor> {
    if BYPASS.load(Ordering::Relaxed) {
        return None;
    }
    // Archives live at ROOT/.justless/runs/RUN.
    let state = directory
        .parent()
        .and_then(Path::parent)
        .unwrap_or(directory);
    let root = state.parent().unwrap_or(state);
    let redactor = lenient(root, state)?;
    let mut clean = CLEAN.lock().unwrap_or_else(|poison| poison.into_inner());
    let clean = *clean
        .entry(directory.to_path_buf())
        .or_insert_with(|| recorded_clean(directory, redactor.fingerprint()));
    (!clean).then_some(redactor)
}

/// Replay originals for the rest of this process. Only `--unredacted` calls it.
pub fn bypass() {
    BYPASS.store(true, Ordering::Relaxed);
}

pub fn unredacted() -> Arg<'static> {
    Arg::new("unredacted")
        .long("unredacted")
        .help("Replay the archived bytes without redacting secrets")
}

fn lenient(root: &Path, state: &Path) -> Option<&'static Redactor> {
    ACTIVE
        .get_or_init(|| {
            let workspace = Workspace {
                root: root.to_path_buf(),
                cwd: root.to_path_buf(),
                state: state.to_path_buf(),
                origin: root.to_path_buf(),
            };
            let key = || KeySource::File(state.join("redact.key"));
            let configured = workspace.settings().and_then(|settings| {
                if settings.redact {
                    Redactor::build(&settings.redact_allow, key()).map(Some)
                } else {
                    Ok(None)
                }
            });
            match configured {
                Ok(redactor) => redactor,
                Err(error) => {
                    note(&CONFIG_NOTE, || {
                        format!("{error:#}; redacting with built-in rules only")
                    });
                    Some(Redactor::build(&[], key()).expect("built-in rules"))
                }
            }
        })
        .as_ref()
}

/// Whether a run's record says its archive holds no secret under these rules. A
/// run whose streams a background process could still extend after the scan is
/// never clean, and neither is one Justless did not finish recording.
fn recorded_clean(directory: &Path, fingerprint: &str) -> bool {
    #[derive(Deserialize)]
    struct Record {
        #[serde(default)]
        redaction: Option<Found>,
        #[serde(default)]
        drained: bool,
        #[serde(default)]
        unfinished: bool,
    }
    crate::text::open_regular(&directory.join("record.json"))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, Record>(BufReader::new(file)).ok())
        .filter(|record| !record.drained && !record.unfinished)
        .and_then(|record| record.redaction)
        .is_some_and(|found| found.count == 0 && found.rules == fingerprint)
}

fn load_key(path: &Path) -> Option<[u8; 32]> {
    match crate::text::read_regular(path) {
        Ok(bytes) => bytes.try_into().ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_key(path),
        Err(_) => None,
    }
}

/// Writes a new random key without replacing one a concurrent process created.
fn create_key(path: &Path) -> Option<[u8; 32]> {
    let directory = path.parent()?;
    if !directory.is_dir() {
        return None;
    }
    let state = RandomState::new();
    let mut seed = Sha256::new();
    for round in 0..4u64 {
        let mut hasher = state.build_hasher();
        hasher.write_u64(round);
        seed.update(hasher.finish().to_le_bytes());
    }
    seed.update(std::process::id().to_le_bytes());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    seed.update(now.as_nanos().to_le_bytes());
    let key: [u8; 32] = seed.finalize().into();
    let mut temporary = tempfile::NamedTempFile::new_in(directory).ok()?;
    temporary.write_all(&key).ok()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Some(key),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            crate::text::read_regular(path).ok()?.try_into().ok()
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn redactor() -> Redactor {
        Redactor::build(&[], KeySource::Fixed(Some(KEY))).unwrap()
    }

    fn redact(redactor: &Redactor, input: &[u8]) -> (Vec<u8>, u64) {
        let mut engine = Engine::new(redactor, WINDOW, HOLD);
        let mut output = Vec::new();
        for chunk in input.chunks(READ_SIZE) {
            engine.feed(chunk, &mut output);
        }
        engine.finish(&mut output);
        (output, engine.count)
    }

    fn text(input: &str) -> String {
        String::from_utf8(redact(&redactor(), input.as_bytes()).0).unwrap()
    }

    /// Deterministic base62 text, so no literal token lives in the repository.
    fn base62(seed: &str, length: usize) -> String {
        const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let mut output = String::new();
        let mut block = Sha256::digest(seed.as_bytes());
        while output.len() < length {
            for byte in block {
                if output.len() < length {
                    output.push(ALPHABET[usize::from(byte) % 62] as char);
                }
            }
            block = Sha256::digest(block);
        }
        output
    }

    fn upper(seed: &str, length: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        Sha256::digest(seed.as_bytes())
            .iter()
            .take(length)
            .map(|byte| ALPHABET[usize::from(*byte) % 32] as char)
            .collect()
    }

    fn hex_lower(seed: &str, length: usize) -> String {
        const ALPHABET: &[u8] = b"0123456789abcdef";
        let mut output = String::new();
        let mut block = Sha256::digest(seed.as_bytes());
        while output.len() < length {
            for byte in block {
                if output.len() < length {
                    output.push(ALPHABET[usize::from(byte) % 16] as char);
                }
            }
            block = Sha256::digest(block);
        }
        output
    }

    fn age_bech32(seed: &str, length: usize) -> String {
        const ALPHABET: &[u8] = b"QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L";
        let mut output = String::new();
        let mut block = Sha256::digest(seed.as_bytes());
        while output.len() < length {
            for byte in block {
                if output.len() < length {
                    output.push(ALPHABET[usize::from(byte) % 32] as char);
                }
            }
            block = Sha256::digest(block);
        }
        output
    }

    fn letters(seed: &str, length: usize) -> String {
        base62(seed, length * 2)
            .chars()
            .filter(char::is_ascii_alphabetic)
            .chain(std::iter::repeat('q'))
            .take(length)
            .collect()
    }

    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut output = String::new();
        for chunk in bytes.chunks(3) {
            let value = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (i, &b)| acc | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    output.push(ALPHABET[(value >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    output.push('=');
                }
            }
        }
        output
    }

    /// A PEM body of `lines` lines of 64 base64 characters.
    fn pem_body(seed: &str, lines: usize) -> Vec<String> {
        let body = base64(base62(seed, lines * 48).as_bytes());
        body.as_bytes()
            .chunks(64)
            .take(lines)
            .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
            .collect()
    }

    fn header(kind: &str) -> String {
        format!("{}BEGIN {kind}PRIVATE KEY-----", "-----")
    }

    fn footer(kind: &str) -> String {
        format!("{}END {kind}PRIVATE KEY-----", "-----")
    }

    fn jwt(seed: &str) -> String {
        let head = base64(br#"{"alg":"HS256","typ":"JWT"}"#).replace('=', "");
        let claims =
            base64(format!(r#"{{"sub":"{}"}}"#, base62(seed, 12)).as_bytes()).replace('=', "");
        format!("{head}.{claims}.{}", base62(&format!("{seed}s"), 43))
    }
    /// One positive sample per kind, built at runtime: (kind, secret, line),
    /// where the line is the template with `$` replaced by the secret.
    fn samples() -> Vec<(&'static str, String, String)> {
        let github = format!("{}{}", "gh", "p_") + &base62("github", 36);
        let aws = format!("{}{}", "AK", "IA") + &upper("aws", 16);
        let gitlab = format!("{}{}", "glp", "at-") + &base62("gitlab", 20);
        let slack = format!("{}{}", "xo", "xb-") + &base62("slack", 24);
        let webhook = base62("webhook", 44);
        let stripe = format!("{}{}", "sk_l", "ive_") + &base62("stripe", 24);
        let anthropic = format!("{}{}", "sk-a", "nt-api03-") + &base62("anthropic", 40);
        let openai = format!("{}{}", "sk-p", "roj-") + &base62("openai", 40);
        let google = format!("{}{}", "AI", "za") + &base62("google", 35);
        let npm = format!("{}{}", "np", "m_") + &base62("npm", 36);
        let pypi = format!("{}{}", "pypi-", "AgEIcHlwaS5vcmc") + &base62("pypi", 60);
        let huggingface = format!("{}{}", "h", "f_") + &letters("hf", 34);
        let token = jwt("jwt");
        let whsec = format!("{}{}", "wh", "sec_") + &base62("whsec", 32);
        let supabase = format!("{}{}", "sb", "p_") + &hex_lower("supabase", 40);
        let vercel = format!("{}{}", "vc", "p_") + &base62("vercel", 24);
        let openrouter = format!("{}{}", "sk-or-", "v1-") + &hex_lower("openrouter", 64);
        let groq = format!("{}{}", "gs", "k_") + &base62("groq", 52);
        let xai = format!("{}{}", "xa", "i-") + &base62("xai", 44);
        let perplexity = format!("{}{}", "pp", "lx-") + &base62("pplx", 44);
        let replicate = format!("{}{}", "r", "8_") + &base62("replicate", 40);
        let fireworks = format!("{}{}", "f", "w_") + &base62("fireworks", 24);
        let google_oauth = format!("{}{}", "ya", "29.") + &base62("google-oauth", 56);
        let sendgrid = format!(
            "{}{}.{}.{}",
            "S",
            "G",
            base62("sg-part1", 22),
            base62("sg-part2", 43)
        );
        let databricks = format!("{}{}{}-2", "da", "pi", hex_lower("databricks", 32));
        let digitalocean = format!("{}{}", "dop_", "v1_") + &hex_lower("digitalocean", 64);
        let tailscale = format!("{}{}", "tskey-", "auth-") + &base62("tailscale", 20);
        let linear = format!("{}{}", "lin_", "api_") + &base62("linear", 40);
        let crates_io = format!("{}{}", "ci", "o") + &base62("cratesio", 32);
        let doppler = format!("{}{}", "dp.", "st.") + &base62("doppler", 44);
        let planetscale = format!("{}{}", "pscale_", "tkn_") + &base62("pscale", 36);
        let age_key = format!("{}{}", "AGE-SECRET-", "KEY-1") + &age_bech32("age-secret", 58);
        let vault = format!("{}{}", "hv", "s.") + &base62("vault-svc", 28);
        let shopify = format!("{}{}", "shpa", "t_") + &hex_lower("shopify-admin", 32);
        let rubygems = format!("{}{}", "ruby", "gems_") + &hex_lower("rubygems-key", 48);
        let postman = format!(
            "{}{}-{}-{}",
            "PM",
            "AK",
            hex_lower("postman-a", 24),
            hex_lower("postman-b", 34)
        );
        let resend = format!(
            "{}{}{}_{}",
            "r",
            "e_",
            base62("resend-id", 8),
            base62("resend-secret", 24)
        );
        let posthog = format!("{}{}", "ph", "x_") + &base62("posthog-personal", 43);
        let neon = format!("{}{}", "na", "pi_") + &base62("neon-pg", 64).to_ascii_lowercase();
        let flyio = format!("{}{}", "fo", "1_") + &base62("flyio-org", 43);
        let cloudflare = format!("{}{}", "cfu", "t_") + &base62("cloudflare-user", 40);
        let grafana = format!("{}{}", "gl", "c_") + &base62("grafana-cloud", 48);
        let atlassian = format!(
            "{}{}{}=A1B2C3D4",
            "ATATT3",
            "xFfGF0",
            base62("atlassian-api", 48)
        );
        let notion = format!("{}{}", "nt", "n_") + &base62("notion-int", 46);
        let sentry = format!(
            "{}{}{}_{}",
            "sntr",
            "ys_",
            base64(br#"{"iat":1700000000,"url":"https://sentry.io","org":"acme"}"#),
            base62("sentry-sig", 43)
        );
        let google_oauth_secret =
            format!("{}{}", "GOC", "SPX-") + &base62("google-oauth-secret", 28);
        let docker = format!("{}{}", "dckr_", "pat_") + &base62("docker-pat", 27);
        let terraform = format!(
            "{}{}.{}.{}",
            base62("tf-head", 14),
            "",
            concat!("atlas", "v1"),
            base62("tf-tail", 67)
        );
        let onepassword = format!("{}{}{}", "ops_", "eyJ", base62("onepassword-sa", 120));
        let pulumi = format!("{}{}", "pu", "l-") + &hex_lower("pulumi-access", 40);
        let pinecone = format!(
            "{}{}{}_{}",
            "pcs",
            "k_",
            base62("pinecone-id", 6),
            base62("pinecone-secret", 63)
        );
        let langsmith = format!(
            "{}{}{}_{}",
            "lsv2_",
            "pt_",
            hex_lower("langsmith-a", 32),
            hex_lower("langsmith-b", 10)
        );
        let password = base62("url", 10);
        let bearer = base62("bearer", 32);
        let generic = base62("generic", 24);
        let url = format!("{}://app:$@db.internal:5432/app", "postgres");
        let authorization = format!("> {}: Bearer $", "Authorization");
        [
            ("github-token", github, "GITHUB_TOKEN=$"),
            ("aws-access-key", aws, "  \"AccessKeyId\": \"$\","),
            ("gitlab-token", gitlab, "token: $"),
            ("slack-token", slack, "export SLACK_BOT=$"),
            (
                "slack-webhook",
                webhook,
                "url = https://hooks.slack.com/services/$",
            ),
            ("stripe-key", stripe, "STRIPE=$"),
            ("anthropic-key", anthropic, "key $ loaded"),
            ("openai-key", openai, "{\"key\": \"$\"}"),
            ("google-api-key", google, "maps?key=$&q=1"),
            ("npm-token", npm, "//registry.npmjs.org/:_authToken=$"),
            ("pypi-token", pypi, "password = $"),
            ("huggingface-token", huggingface, "HF $"),
            ("jwt", token, "cookie: session=$; Path=/"),
            ("webhook-secret", whsec, "STRIPE_WEBHOOK_SECRET=$"),
            ("supabase-key", supabase, "SUPABASE_ACCESS_TOKEN=$"),
            ("vercel-token", vercel, "VERCEL_TOKEN=$"),
            ("openrouter-key", openrouter, "OPENROUTER_API_KEY=$"),
            ("groq-key", groq, "GROQ_API_KEY=$"),
            ("xai-key", xai, "XAI_API_KEY=$"),
            ("perplexity-key", perplexity, "PERPLEXITY_API_KEY=$"),
            ("replicate-token", replicate, "REPLICATE_API_TOKEN=$"),
            ("fireworks-key", fireworks, "FIREWORKS_API_KEY=$"),
            ("google-oauth-token", google_oauth, "access_token=$"),
            ("sendgrid-key", sendgrid, "SENDGRID_API_KEY=$"),
            ("databricks-token", databricks, "DATABRICKS_TOKEN=$"),
            ("digitalocean-token", digitalocean, "DIGITALOCEAN_TOKEN=$"),
            ("tailscale-key", tailscale, "TS_AUTHKEY=$"),
            ("linear-key", linear, "LINEAR_API_KEY=$"),
            ("crates-io-token", crates_io, "CARGO_REGISTRY_TOKEN=$"),
            ("doppler-token", doppler, "DOPPLER_TOKEN=$"),
            ("planetscale-token", planetscale, "PSCALE_TOKEN=$"),
            ("age-secret-key", age_key, "SOPS_AGE_KEY=$"),
            ("vault-token", vault, "VAULT_TOKEN=$"),
            ("shopify-token", shopify, "SHOPIFY_ADMIN_TOKEN=$"),
            ("rubygems-key", rubygems, "GEM_HOST_API_KEY=$"),
            ("postman-key", postman, "POSTMAN_API_KEY=$"),
            ("resend-key", resend, "RESEND_API_KEY=$"),
            ("posthog-key", posthog, "POSTHOG_PERSONAL_API_KEY=$"),
            ("neon-key", neon, "NEON_API_KEY=$"),
            ("flyio-token", flyio, "FLY_API_TOKEN=$"),
            ("cloudflare-token", cloudflare, "CLOUDFLARE_API_TOKEN=$"),
            ("grafana-token", grafana, "GRAFANA_CLOUD_TOKEN=$"),
            ("atlassian-token", atlassian, "ATLASSIAN_API_TOKEN=$"),
            ("notion-token", notion, "NOTION_TOKEN=$"),
            ("sentry-token", sentry, "SENTRY_AUTH_TOKEN=$"),
            (
                "google-oauth-secret",
                google_oauth_secret,
                "GOOGLE_CLIENT_SECRET=$",
            ),
            ("docker-token", docker, "DOCKER_PAT=$"),
            ("terraform-token", terraform, "TF_TOKEN_app_terraform_io=$"),
            (
                "onepassword-token",
                onepassword,
                "OP_SERVICE_ACCOUNT_TOKEN=$",
            ),
            ("pulumi-token", pulumi, "PULUMI_ACCESS_TOKEN=$"),
            ("pinecone-key", pinecone, "PINECONE_API_KEY=$"),
            ("langsmith-key", langsmith, "LANGSMITH_API_KEY=$"),
            ("url-password", password, url.as_str()),
            ("authorization", bearer, authorization.as_str()),
            ("secret", generic, "API_KEY=\"$\""),
        ]
        .into_iter()
        .map(|(kind, secret, template)| (kind, secret.clone(), template.replace('$', &secret)))
        .collect()
    }

    #[test]
    fn each_kind_replaces_its_whole_secret_and_nothing_else() {
        let redactor = redactor();
        for (kind, secret, line) in samples() {
            let (output, count) = redact(&redactor, format!("{line}\n").as_bytes());
            let output = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{kind}: {output}");
            let marker = String::from_utf8(redactor.marker(kind, secret.as_bytes())).unwrap();
            assert_eq!(
                output,
                format!("{}\n", line.replace(&secret, &marker)),
                "{kind}"
            );
            assert!(!output.contains(&secret[secret.len() - 8..]), "{kind}");
        }
    }

    #[test]
    fn secrets_are_found_in_common_contexts() {
        let github = format!("{}{}", "gh", "o_") + &base62("contexts", 36);
        let generic = base62("value", 20);
        let scheme = "https";
        let cases = [
            format!("[remote \"origin\"]\n\turl = {scheme}://bot:{github}@github.com/o/r.git"),
            format!("data:\n  api_key: {generic}\n"),
            format!("\x1b[32mtoken\x1b[0m={generic}"),
            format!(r#"{{"rendered":"let token = \"{generic}\";"}}"#),
            format!(r#"{{"headers": {{"Authorization": "Bearer {generic}"}}}}"#),
            format!(r#"{{"Authorization\":\"Bearer {generic}\""}}"#),
            format!("mysql --password {generic} -h db"),
            format!("{}{}", "AWS_SECRET_ACCESS_KEY=", base62("aws-secret", 40)),
        ];
        let redactor = redactor();
        for case in cases {
            let (output, count) = redact(&redactor, case.as_bytes());
            let output = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{case:?} -> {output}");
            assert!(
                !output.contains(&generic) && !output.contains(&github),
                "{output}"
            );
            assert!(output.contains("[redacted:"), "{output}");
        }
    }

    #[test]
    fn random_letters_after_a_dashed_prefix_are_a_secret_like_bare_ones() {
        let random = letters("prefixed", 32);
        let prefix = format!("{}{}", "sk-l", "ive-");
        let redactor = redactor();
        for case in [
            format!("API_TOKEN={prefix}{random}"),
            format!("API_TOKEN={random}"),
            format!("token: acme_{random}"),
            format!("token: sk-beta-z{random}"),
        ] {
            let (output, count) = redact(&redactor, case.as_bytes());
            let output = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{case:?} -> {output}");
            assert!(!output.contains(&random), "{output}");
        }
        // Names made of words, and short or CamelCase parts, stay as they are.
        for case in [
            "token: tokio_util.sync.CancellationToken",
            "secret = self.XMLHttpRequestEventTargetHandlers.get",
            "secret = self.XMLHttpRequestEventTargetHandlers",
            "token: production_XMLHttpRequestEventTargetHandlers",
            "token: acme_CamelCaseIdentifierWithManyDistinctLettersQuxZip2",
            "token: auth_GoogleOAuthProviderV2",
            "token: kcf_string_TokenizerAttributeLatinTranscription",
            "api_key: ML_KEM_512_SHARED_SECRET_LENGTH",
            "password: hashed_password.verify_against_stored",
        ] {
            let (output, count) = redact(&redactor, case.as_bytes());
            assert_eq!(count, 0, "{case:?} -> {}", String::from_utf8_lossy(&output));
        }
        // A key inside a flag's value hides the whole value, not only the key.
        let case = format!(
            "deploy --{} hunter2Abc,token={prefix}{random} --yes",
            "password"
        );
        let (output, count) = redact(&redactor, case.as_bytes());
        let output = String::from_utf8(output).unwrap();
        assert_eq!(count, 1, "{output}");
        assert!(
            output.starts_with("deploy --password [redacted:secret:")
                && output.ends_with("] --yes"),
            "{output}"
        );
    }

    #[test]
    fn ordinary_code_and_logs_stay_byte_identical() {
        let placeholder = format!("{}{}", "gh", "p_") + &"x".repeat(36);
        let scheme = "postgres";
        let negatives = [
            "token = generate_token(rng)".to_owned(),
            r#"let password = std::env::var("DB_PASSWORD")?;"#.to_owned(),
            "secret = hashlib.sha256(x)".to_owned(),
            format!("aws_access_key_id = {}{}", "AKIAIOSFODNN7", "EXAMPLE"),
            "export GITHUB_TOKEN=$GITHUB_TOKEN".to_owned(),
            "curl -H \"Authorization: Bearer ${TOKEN}\" https://api".to_owned(),
            format!("{scheme}://user:password@localhost/db"),
            format!("{scheme}://user:****@github.com/x"),
            "max_tokens = 4096".to_owned(),
            r#""token_count": 267459,"#.to_owned(),
            "error: unexpected token `}` in expression".to_owned(),
            r#"tokenizers = "0.15.2""#.to_owned(),
            r#""js-tokens": "^4.0.0","#.to_owned(),
            r#"password: "changeme123456""#.to_owned(),
            format!("GITHUB_TOKEN={placeholder}"),
            "Author: Jane Doe <jane@example.org>".to_owned(),
            "credential.helper=osxkeychain".to_owned(),
            "PWD=/Users/x/dev/justless".to_owned(),
            "apiVersion: rbac.authorization.k8s.io/v1".to_owned(),
            "kube-apiserver --authorization-mode=Node,RBAC".to_owned(),
            "shared_secret_size: ML_KEM_512_SHARED_SECRET_LENGTH".to_owned(),
            "let t = child1_token.child_token;".to_owned(),
            r#""secret_name": "app-config-123456""#.to_owned(),
            format!("The `{}` header opens a key.", header("")),
            format!("assert!(pem.starts_with(\"{}\"));", header("")),
            "-----BEGIN CERTIFICATE-----".to_owned(),
            base64(base62("certificate", 48).as_bytes()),
            "-----END CERTIFICATE-----".to_owned(),
            r#"checksum = "8f9e1f2b6a1c5ed7c3a1e4f0b2d6c8e9a7b5d3f1e2c4a6b8d0f1e3c5a7b9d1f3""#
                .to_owned(),
            r#""integrity": "sha512-abcDEF0123456789+/abcDEF0123456789==","#.to_owned(),
            "feat(secret-redaction): keep secrets out of previews".to_owned(),
            "fix(token): count tokens in streaming responses".to_owned(),
            "    Finished `test` profile [unoptimized + debuginfo] target(s)".to_owned(),
            "warning: unused variable: `token`".to_owned(),
            "POSTGRES_PASSWORD=postgres".to_owned(),
            "password=hunter2".to_owned(),
            // Type annotations seen in crate sources.
            "    let der_private_key_buffer: EcPrivateKeyRfc5915Der = key.as_der()?;".to_owned(),
            "pub const PrivateKeyAttestMask: X509CertificateTemplatePrivateKeyFlag = X(1);"
                .to_owned(),
            "    pub PresentHistoryToken: D3DKMT_PRESENTHISTORYTOKEN,".to_owned(),
            "    private_key: Ed25519PrivateKey".to_owned(),
            "fn derive(secret: &X25519SharedSecret, params: Argon2Params)".to_owned(),
            "    let raw_private_key: Curve25519SeedBin<'_> = private_key".to_owned(),
        ];
        let redactor = redactor();
        for line in negatives {
            let input = format!("{line}\n");
            let (output, count) = redact(&redactor, input.as_bytes());
            assert_eq!(count, 0, "{line}");
            assert_eq!(output, input.as_bytes(), "{line}");
            assert!(matches!(redactor.bytes(input.as_bytes()), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let redactor = redactor();
        let mut lines: Vec<String> = samples().into_iter().map(|(_, _, line)| line).collect();
        lines.push(private_key_block("idempotent", "RSA ", 4).join("\n"));
        lines.push(encrypted_block("idem-enc").join("\n"));
        for line in lines {
            let once = redactor.bytes(line.as_bytes()).into_owned();
            assert_ne!(once, line.as_bytes());
            assert_eq!(redactor.bytes(&once), Cow::Borrowed(&once[..]), "{line}");
        }
        let without = Redactor::build(&[], KeySource::Fixed(None)).unwrap();
        let scheme = "https";
        let line = format!("{scheme}://u:{}@h", base62("nohash", 12));
        let once = without.bytes(line.as_bytes()).into_owned();
        assert_eq!(
            once,
            format!("{scheme}://u:[redacted:url-password]@h").as_bytes()
        );
        assert_eq!(without.bytes(&once), Cow::Borrowed(&once[..]));
    }

    #[test]
    fn markers_are_keyed_and_stable() {
        let redactor = redactor();
        let secret = format!("{}{}", "gh", "p_") + &base62("stable", 36);
        let input = format!("a={secret}\nb={secret}\n");
        let output = String::from_utf8(redact(&redactor, input.as_bytes()).0).unwrap();
        let markers: Vec<_> = output.lines().map(|l| &l[2..]).collect();
        assert_eq!(markers[0], markers[1]);
        let again = redact(&super::tests::redactor(), input.as_bytes()).0;
        assert_eq!(again, output.as_bytes());
        let other = Redactor::build(&[], KeySource::Fixed(Some([8; 32]))).unwrap();
        assert_ne!(redact(&other, input.as_bytes()).0, output.as_bytes());
        // SHA-256([7; 32] || 0x00 || "abc") starts 0fa0, computed independently.
        assert_eq!(redactor.marker("secret", b"abc"), b"[redacted:secret:0fa0]");
        let none = Redactor::build(&[], KeySource::Fixed(None)).unwrap();
        assert_eq!(none.marker("jwt", b"abc"), b"[redacted:jwt]");
    }

    #[test]
    fn terminators_bytes_and_colors_are_preserved() {
        let redactor = redactor();
        let secret = base62("terminators", 20);
        let input = format!("a\r\ntoken={secret}\r\n\nlast token={secret}");
        let (output, count) = redact(&redactor, input.as_bytes());
        assert_eq!(count, 2);
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches('\n').count(), 3);
        assert_eq!(output.matches("\r\n").count(), 2);
        assert!(!output.ends_with('\n') && !output.contains(&secret));

        let mut invalid = b"\xff\xfe password=".to_vec();
        invalid.extend_from_slice(secret.as_bytes());
        invalid.extend_from_slice(b" \xc3\x28\n");
        let (output, count) = redact(&redactor, &invalid);
        assert_eq!(count, 1);
        assert!(output.starts_with(b"\xff\xfe password=[redacted:secret:"));
        assert!(output.ends_with(b"] \xc3\x28\n"));

        let colored = b"\x1b[1mtoken\x1b[0m count: 3\n";
        assert_eq!(redact(&redactor, colored).0, colored);
        let colored = format!("\x1b[32mtoken\x1b[0m={secret}\n");
        let output = String::from_utf8(redact(&redactor, colored.as_bytes()).0).unwrap();
        assert!(output.starts_with("token=[redacted:secret:"), "{output}");

        let mut binary = Vec::new();
        let mut block = Sha256::digest(b"binary");
        for _ in 0..4096 {
            binary.extend_from_slice(&block);
            block = Sha256::digest(block);
        }
        let (output, count) = redact(&redactor, &binary);
        assert_eq!((output, count), (binary.clone(), 0));
    }

    fn private_key_block(seed: &str, kind: &str, lines: usize) -> Vec<String> {
        let mut block = vec![header(kind)];
        block.extend(pem_body(seed, lines));
        block.push(footer(kind));
        block
    }

    fn encrypted_block(seed: &str) -> Vec<String> {
        let mut block = vec![
            header("RSA "),
            "Proc-Type: 4,ENCRYPTED".to_owned(),
            "DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF".to_owned(),
            String::new(),
        ];
        block.extend(pem_body(seed, 3));
        block.push(footer("RSA "));
        block
    }

    #[test]
    fn private_key_blocks_keep_their_lines() {
        let redactor = redactor();
        for kind in ["RSA ", "EC ", "OPENSSH ", "ENCRYPTED ", ""] {
            let block = private_key_block(kind, kind, 5);
            let input = format!("before\n{}\nafter\n", block.join("\n"));
            let (output, count) = redact(&redactor, input.as_bytes());
            assert_eq!(count, 1, "{kind}");
            let output = String::from_utf8(output).unwrap();
            let lines: Vec<_> = output.lines().collect();
            assert_eq!(lines.len(), 9);
            assert_eq!(lines[1], header(kind));
            assert!(lines[2].starts_with("[redacted:private-key:"), "{output}");
            assert!(lines[3..6].iter().all(|line| line.is_empty()), "{output}");
            assert_eq!(lines[7], footer(kind));
            assert_eq!(lines[8], "after");
        }
        let (output, count) = redact(&redactor, encrypted_block("enc").join("\n").as_bytes());
        assert_eq!(count, 1);
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(lines[1..4].iter().all(|line| line.is_empty()), "{output}");
        assert!(lines[4].starts_with("[redacted:private-key:"), "{output}");
    }

    #[test]
    fn key_blocks_hash_every_material_line() {
        // Unencrypted OpenSSH keys of one type share their first body line.
        let redactor = redactor();
        let first = pem_body("shared", 1).remove(0);
        let block = |seed: &str| {
            let mut lines = vec![header("OPENSSH "), first.clone()];
            lines.extend(pem_body(seed, 3));
            lines.push(footer("OPENSSH "));
            lines.join("\n")
        };
        let one = redact(&redactor, block("one").as_bytes()).0;
        let two = redact(&redactor, block("two").as_bytes()).0;
        assert_ne!(one, two);
    }

    #[test]
    fn keys_inside_string_literals_and_json() {
        let redactor = redactor();
        let body = pem_body("literal", 3);
        let literal = format!(
            "const KEY: &str = \"{}\\n\\\n{}\\n\\\n{}\\n\\\n{}\\n\\\n{}\\n\";\n",
            header(""),
            body[0],
            body[1],
            body[2],
            footer("")
        );
        let (output, count) = redact(&redactor, literal.as_bytes());
        let output = String::from_utf8(output).unwrap();
        assert_eq!(count, 1, "{output}");
        assert_eq!(output.lines().count(), 5);
        let lines: Vec<_> = output.lines().collect();
        assert!(lines[1].starts_with("[redacted:private-key:") && lines[1].ends_with("\\n\\"));
        assert_eq!(lines[2], "\\n\\");

        let json = format!(
            r#"{{"private_key": "{}\n{}\n{}\n{}\n"}}"#,
            header(""),
            body[0],
            body[1],
            footer("")
        );
        let output = String::from_utf8(redact(&redactor, json.as_bytes()).0).unwrap();
        assert!(!output.contains(&body[0][..20]) && !output.contains(&body[1][..20]));
        assert!(
            serde_json::from_str::<serde_json::Value>(&output).is_ok(),
            "{output}"
        );

        let truncated = format!(r#""{}\n{}\n{}"#, header(""), body[0], body[1]);
        let output = String::from_utf8(redact(&redactor, truncated.as_bytes()).0).unwrap();
        assert!(!output.contains(&body[0][..20]), "{output}");
    }

    #[test]
    fn unterminated_and_short_blocks() {
        let redactor = redactor();
        let body = pem_body("open", 3);
        let input = format!(
            "{}\n{}\n{}\nnot a body line: done\n",
            header(""),
            body[0],
            body[1]
        );
        let (output, count) = redact(&redactor, input.as_bytes());
        let output = String::from_utf8(output).unwrap();
        assert_eq!(count, 1);
        assert!(!output.contains(&body[0]) && output.ends_with("not a body line: done\n"));
        assert_eq!(output.lines().count(), 4);

        let at_end = format!("{}\n{}\n{}", header(""), body[0], body[1]);
        let (output, count) = redact(&redactor, at_end.as_bytes());
        assert_eq!(count, 1);
        assert!(!String::from_utf8(output).unwrap().contains(&body[1]));

        let short = format!("{}\nabc\nxyz\n{}\n", header(""), footer(""));
        assert_eq!(redact(&redactor, short.as_bytes()), (short.into_bytes(), 0));
        let empty = format!("{}\n{}\n", header(""), footer(""));
        assert_eq!(redact(&redactor, empty.as_bytes()), (empty.into_bytes(), 0));

        let long = private_key_block("long", "", PEM_LINES + 10).join("\n");
        let (output, count) = redact(&redactor, long.as_bytes());
        let output = String::from_utf8(output).unwrap();
        // The block ends at PEM_LINES lines; the body lines left before the footer
        // get a marker of their own.
        assert_eq!(count, 2);
        assert_eq!(output.lines().count(), PEM_LINES + 12);
        assert!(
            output
                .lines()
                .skip(2)
                .take(PEM_LINES - 1)
                .all(str::is_empty)
        );
        let rest: Vec<&str> = output.lines().skip(PEM_LINES + 1).collect();
        assert!(rest[0].starts_with("[redacted:private-key:"), "{}", rest[0]);
        assert!(rest[1..10].iter().all(|line| line.is_empty()), "{rest:?}");
    }

    #[test]
    fn base64_encoded_private_keys_but_not_certificates() {
        let redactor = redactor();
        let key = private_key_block("k8s", "", 4).join("\n");
        let encoded = base64(key.as_bytes());
        let line = format!("  tls.key: {encoded}\n");
        let (output, count) = redact(&redactor, line.as_bytes());
        assert_eq!(count, 1);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .starts_with("  tls.key: [redacted:private-key:")
        );
        let certificate = format!(
            "{}BEGIN CERTIFICATE-----\n{}\n",
            "-----",
            pem_body("cert", 4).join("\n")
        );
        let line = format!("  tls.crt: {}\n", base64(certificate.as_bytes()));
        assert_eq!(redact(&redactor, line.as_bytes()).1, 0);
    }

    #[test]
    fn single_line_keys() {
        let redactor = redactor();
        let body = pem_body("single", 2).join("");
        for line in [
            format!("{}{}{}", header("RSA "), body, footer("RSA ")),
            format!("KEY=\"{}\\n{}\\n{}\"", header(""), body, footer("")),
            format!("KEY=\"{}\\n{}", header(""), body),
        ] {
            let (output, count) = redact(&redactor, line.as_bytes());
            assert_eq!(count, 1, "{line}");
            assert!(!String::from_utf8(output).unwrap().contains(&body[..32]));
        }
    }

    /// A key block whose lines carry `prefix(line number)`, with a trailing newline.
    fn prefixed(seed: &str, prefix: impl Fn(usize) -> String) -> String {
        private_key_block(seed, "", 6)
            .iter()
            .enumerate()
            .map(|(index, line)| format!("{}{line}\n", prefix(index + 1)))
            .collect()
    }

    /// A key block base64-encoded and wrapped at `width`, with a trailing newline.
    fn wrapped(seed: &str, width: usize) -> String {
        let block = private_key_block(seed, "", 6).join("\n") + "\n";
        base64(block.as_bytes())
            .as_bytes()
            .chunks(width)
            .map(|line| format!("{}\n", std::str::from_utf8(line).unwrap()))
            .collect()
    }

    fn key_marker(output: &str) -> &str {
        let start = output.find("[redacted:private-key:").expect("marker");
        &output[start..start + 27]
    }

    #[test]
    fn prefixed_colored_and_wrapped_blocks() {
        let redactor = redactor();
        let body = pem_body("", 6);
        let plain = text(&prefixed("", |_| String::new()));
        let expected = key_marker(&plain).to_owned();
        let shapes: [&dyn Fn(usize) -> String; 7] = [
            &|n| format!("{n}:"),
            &|n| {
                format!(
                    "id_rsa{}{n}{}",
                    if n == 1 { ":" } else { "-" },
                    if n == 1 { ":" } else { "-" }
                )
            },
            &|n| format!("{n:>6}\t"),
            &|n| if n % 2 == 0 { "-".into() } else { "+".into() },
            &|n| format!("2026-11-18T10:00:{n:02}.{}Z ", "5".repeat(n % 4 + 1)),
            &|_| "\x1b[32m+\x1b[m\x1b[32m".into(),
            &|_| "    ".into(),
        ];
        for shape in shapes {
            let input = prefixed("", shape);
            let (output, count) = redact(&redactor, input.as_bytes());
            let output = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{input}");
            assert_eq!(key_marker(&output), expected, "{output}");
            assert_eq!(output.lines().count(), input.lines().count());
            assert!(
                body.iter().all(|line| !output.contains(&line[..32])),
                "{output}"
            );
            // The prefix of the first body line stays.
            let second = input.lines().nth(1).unwrap();
            let prefix = &second[..second.find(&body[0]).unwrap()];
            let prefix = ANSI.replace_all(prefix.as_bytes(), &b""[..]);
            assert!(
                output
                    .lines()
                    .nth(1)
                    .unwrap()
                    .as_bytes()
                    .starts_with(&prefix)
            );
            assert_eq!(
                redactor.bytes(output.as_bytes()),
                Cow::Borrowed(output.as_bytes())
            );
        }

        let one = text(&wrapped("wrapped", 64));
        let two = text(&wrapped("wrapped", 76));
        assert_eq!(key_marker(&one), key_marker(&two));
        assert!(one.lines().skip(1).all(str::is_empty), "{one}");
        assert_ne!(key_marker(&one), key_marker(&text(&wrapped("other", 64))));
        // A short line that does not end the key is not part of it.
        let mut cut = wrapped("cut", 64);
        cut.truncate(cut.rfind('\n').unwrap());
        cut.truncate(cut.rfind('\n').unwrap() + 1);
        let output = text(&format!("{cut}done\n"));
        assert!(output.ends_with("\ndone\n"), "{output}");
    }

    #[test]
    fn chunked_input_matches_whole_input() {
        let redactor = redactor();
        let mut input = String::new();
        for (_, _, line) in samples() {
            input.push_str(&line);
            input.push_str("\r\n");
        }
        input.push_str(&private_key_block("chunks", "EC ", 3).join("\n"));
        input.push('\n');
        input.push_str(&prefixed("chunks-diff", |n| format!("\x1b[32m{n}:\x1b[m")));
        input.push_str(&wrapped("chunks-b64", 64));
        input.push_str("\x1b[31mpassword\x1b[0m: ");
        input.push_str(&base62("ansi", 16));
        let whole = redactor.bytes(input.as_bytes()).into_owned();
        for size in [1, 7, 4096] {
            let mut engine = Engine::new(&redactor, WINDOW, HOLD);
            let mut output = Vec::new();
            for chunk in input.as_bytes().chunks(size) {
                engine.feed(chunk, &mut output);
            }
            engine.finish(&mut output);
            assert_eq!(output, whole, "chunk size {size}");
        }
        let mut reader = Reader::new(input.as_bytes(), Some(&redactor));
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, whole);
        assert_eq!(reader.found().count, samples().len() as u64 + 4);
        assert_eq!(reader.found().rules, redactor.fingerprint());
    }

    fn windowed(redactor: &Redactor, input: &[u8], window: usize, hold: usize) -> Vec<u8> {
        let mut engine = Engine::new(redactor, window, hold);
        let mut output = Vec::new();
        for chunk in input.chunks(97) {
            engine.feed(chunk, &mut output);
        }
        engine.finish(&mut output);
        output
    }

    #[test]
    fn long_lines_match_whole_line_redaction_wherever_windows_fall() {
        let redactor = redactor();
        let (window, hold) = (4096, 512);
        let filler = base62("filler", 3 * window);
        let secret = format!("{}{}", "gh", "p_") + &base62("window", 36);
        let generic = base62("generic-window", 30);
        let symbols = format!("{}$(x)@y,", base62("symbols-window", 20));
        let url = format!("redis://u:{}@h", base62("url-window", 12));
        // A flag's value holding a prefixed key: two keyword matches that merge
        // into one marker (Round 14), wherever the window cuts them.
        let merged = format!(
            "hunter2Abc,token={}{}{}",
            "sk-l",
            "ive-",
            letters("merged-window", 32)
        );
        let flag = format!(" --{} ", "password");
        // Sweep across both the hold-back cut and the window end.
        for offset in (window - hold - 300..window + 300).step_by(7) {
            for (value, prefix) in [
                (&secret, " "),
                (&generic, " api_key="),
                (&symbols, " password="),
                (&url, " "),
                (&merged, flag.as_str()),
            ] {
                let mut line = filler[..offset].to_owned();
                line.push_str(prefix);
                line.push_str(value);
                line.push(' ');
                line.push_str(&filler[offset..]);
                line.push('\n');
                let (expected, count) = redact(&redactor, line.as_bytes());
                assert_ne!(expected, line.as_bytes());
                assert_eq!(count, 1, "offset {offset}");
                assert_eq!(
                    windowed(&redactor, line.as_bytes(), window, hold),
                    expected,
                    "offset {offset}"
                );
            }
        }
    }

    #[test]
    fn long_runs_without_secrets_pass_unchanged() {
        let redactor = redactor();
        let run = base64(base62("unbroken", 3 * 1024 * 1024).as_bytes());
        let input = format!("{run}\nnext\n");
        let mut reader = Reader::new(input.as_bytes(), Some(&redactor));
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(reader.found().count, 0);
        assert!(output == input.as_bytes());
        let engine = reader.engine.as_ref().unwrap();
        assert!(engine.line.capacity() <= WINDOW + HOLD + READ_SIZE);
    }

    #[test]
    fn long_secrets_crossing_a_window_are_fully_masked() {
        let redactor = redactor();
        let value = base62("very long value", 20 * 1024);
        let line = format!("{} token={value} tail\n", "-".repeat(3000));
        let output = windowed(&redactor, line.as_bytes(), 8192, 1024);
        let text = String::from_utf8(output).unwrap();
        assert!(text.ends_with(" tail\n") && text.contains("token=[redacted:secret:"));
        assert!(
            value
                .as_bytes()
                .windows(8)
                .step_by(5)
                .all(|w| !text.contains(std::str::from_utf8(w).unwrap())),
        );
        assert_eq!(
            text,
            String::from_utf8(redact(&redactor, line.as_bytes()).0).unwrap()
        );
        // Punctuation after a value that runs past a window is absorbed with it,
        // wherever the window falls.
        for offset in (0..64).step_by(3) {
            let line = format!("{} token={value}, tail\n", "-".repeat(3000 + offset));
            let text = String::from_utf8(windowed(&redactor, line.as_bytes(), 8192, 1024)).unwrap();
            assert!(text.ends_with(" tail\n"), "{offset}");
            assert!(!text.contains(&value[value.len() - 16..]), "{offset}");
        }
    }

    #[test]
    fn word_boundaries_hold_at_window_starts() {
        let redactor = redactor();
        let (window, hold) = (4096, 512);
        let secret = format!("{}{}", "gh", "p_") + &base62("boundary", 36);
        // The token starts inside an alphanumeric run, so `\b` must not match even
        // where a window happens to begin.
        for offset in (window - hold - 40..window - hold + 40).step_by(3) {
            let mut line = "a".repeat(offset);
            line.push_str(&secret);
            line.push('\n');
            assert_eq!(redact(&redactor, line.as_bytes()).1, 0);
            assert_eq!(
                windowed(&redactor, line.as_bytes(), window, hold),
                line.as_bytes()
            );
        }
    }

    #[test]
    fn real_size_window_with_a_secret_at_the_boundary() {
        let redactor = redactor();
        let secret = base62("real-size", 24);
        let mut line = "z".repeat(WINDOW - HOLD - 5);
        line.push_str(" password=");
        line.push_str(&secret);
        line.push(' ');
        line.push_str(&"y".repeat(2 * WINDOW));
        line.push('\n');
        let mut reader = Reader::with_window(line.as_bytes(), &redactor, WINDOW, HOLD);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(reader.found().count, 1);
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 1);
        assert_eq!(output, redact(&redactor, line.as_bytes()).0);
        assert!(reader.engine.as_ref().unwrap().line.capacity() < WINDOW + HOLD + READ_SIZE + 64);
    }

    #[test]
    fn allowlist_and_fingerprint() {
        let value = base62("allowed", 24);
        let line = format!("password={value}EXAMPLEX\n");
        assert_eq!(text(&line), line);
        let line = format!("password={value}\n");
        let allow = vec![format!("^{}", &value[..6])];
        let allowed = Redactor::build(&allow, KeySource::Fixed(None)).unwrap();
        assert_eq!(redact(&allowed, line.as_bytes()).1, 0);
        assert_eq!(redact(&redactor(), line.as_bytes()).1, 1);
        assert_ne!(allowed.fingerprint(), redactor().fingerprint());
        assert!(redactor().fingerprint().starts_with("r8-"));

        let error = Redactor::build(&["[".to_owned()], KeySource::Fixed(None))
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("redact_allow: invalid pattern '['"),
            "{error}"
        );
        let error = Redactor::build(&["x*".to_owned()], KeySource::Fixed(None))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("matches empty text"), "{error}");
    }

    #[test]
    fn every_positive_holds_a_trigger() {
        for (kind, _, line) in samples() {
            assert!(PREFILTER.is_match(line.as_bytes()), "{kind}");
            assert_ne!(candidate_rules(line.as_bytes()), 0, "{kind}");
        }
        assert!(SPECS.len() > 32 && SPECS.len() <= 64);
        for spec in SPECS {
            // Each rule names its trigger literally, so the prefilter cannot miss it.
            let lowered = spec.pattern.to_ascii_lowercase();
            assert!(
                TRIGGERS
                    .iter()
                    .any(|t| spec.pattern.contains(&t.replace('.', r"\.")))
                    || KEYWORDS.iter().any(|k| lowered.contains(k))
                    || spec.pattern.contains("(?:A3T[A-Z0-9]|AKIA")
                    || spec.pattern.contains("gl(?:pat")
                    || spec.pattern.contains("xox[")
                    || spec.pattern.contains("(?:ghp|gho")
                    || spec.pattern.contains("[rs]k_live_")
                    || spec.pattern.contains("do[por]_v1_")
                    || spec.pattern.contains(r"dp\.(?:st|pt|ct|sa)\.")
                    || spec.pattern.contains(r"hv[sbr]\.")
                    || spec.pattern.contains("shp(?:at")
                    || spec.pattern.contains("cf[ua]t_")
                    || spec.pattern.contains("dckr_(?:pat|oat)_")
                    || spec.pattern.contains("lsv2_(?:pt|sk)_")
                    || spec.pattern.contains("api[_.-]?key"),
                "{}",
                spec.kind
            );
        }
    }

    #[test]
    fn decoder_and_helpers() {
        assert_eq!(
            decode_base64(base64(b"hello world!").as_bytes()),
            b"hello world!"
        );
        assert!(identifier_chain(b"ML_KEM_512_SHARED_SECRET_LENGTH"));
        assert!(identifier_chain(b"password.encode_utf16"));
        assert!(!identifier_chain(b"a8F3kQ9zR2"));
        for path in [
            &b"./target/debug"[..],
            b"/Users/Alice/MyProject/.secrets/creds-2024.json",
            b"models/llama-3.1-8b/tokenizer.model",
            b"C:/Users/Bob/AppData/Local/token.txt",
        ] {
            assert!(path_shaped(path), "{}", String::from_utf8_lossy(path));
        }
        assert!(!path_shaped(b"/x+049UNErhjZhmElZuZ1Y9tDRd6GtHUlsTizT2D"));
        assert!(!path_shaped(b"/xQ049UNErhjZhmElZuZ1Y9tDRd6GtHUlsTizT2D"));
        assert!(type_name(b"Ed25519PrivateKey") && type_name(b"&X25519SharedSecret"));
        assert!(!type_name(b"KeyLm2Qp7Rt4Vw8ZnB3c"));
        let line = b"f(token=abc123)), x";
        assert_eq!(trim(line, 8..15, false), 8..14);
        assert_eq!(trim(b"(a1)", 0..4, false), 0..4);
        assert_eq!(trim(b"abc),", 0..5, true), 0..5);
        assert_eq!(Prefix::new(b"id_rsa:12:").find(b"id_rsa-13-MIIE"), Some(10));
        assert_eq!(Prefix::new(b"     9\t").find(b"    10\tMIIE"), Some(7));
        assert_eq!(Prefix::new(b"+").find(b"-MIIE"), Some(1));
        assert_eq!(Prefix::new(b"12:").find(b"MIIE"), None);
        assert!(ends_key(
            base64(b"...\n-----END PRIVATE KEY-----\n").as_bytes()
        ));
        assert!(!ends_key(format!("{}done", base64(b"-----\n")).as_bytes()));
        assert_eq!(base64_bytes(br"ab\ncd\r=="), 6);
        assert!(entropy(b"aaaaaaaaaaaa") < 0.1);
    }

    #[test]
    fn prefilter_fast_path_preserves_full_parity_and_zero_alloc_borrowing() {
        let redactor = redactor();
        // 1. Clean multi-KB text with abundant non-secret triggers (URLs, code
        //    keywords, placeholders, PEM certificates) hits the zero-alloc
        //    Cow::Borrowed fast path and triggers zero false-positive rules.
        let mut clean = String::new();
        for i in 0..200 {
            clean.push_str(&format!(
                "row {i:03}: see https://docs.example.com/api/v1/items/{i} and token count is {i}\n"
            ));
            clean.push_str(
                "    let password = std::env::var(\"DB_PASSWORD\")?; // warning: unused token\n",
            );
        }
        assert!(clean.len() > 24 * 1024);
        assert!(
            matches!(redactor.text(&clean), Cow::Borrowed(s) if std::ptr::eq(s, clean.as_str()))
        );
        assert_eq!(
            candidate_rules(b"see https://docs.example.com/api/v1/items/42"),
            0
        );
        assert_eq!(candidate_rules(b"warning: unused variable token"), 0);
        assert_eq!(candidate_rules(b"-----BEGIN CERTIFICATE-----"), 0);

        // 2. Every secret category (PEM multi-line/single-line/base64, JWT,
        //    AWS AKIA/ASIA, GitHub ghp_/github_pat_, Anthropic, OpenAI, URL
        //    creds, Authorization/Bearer, .env assignment, CLI flag) matches
        //    streaming Engine output byte-for-byte and never leaks its secret.
        let asia = format!("{}{}", "AS", "IA") + &upper("asia-parity", 16);
        let pat = format!("{}{}", "github_", "pat_") + &base62("pat-parity", 82);
        let legacy_oai = format!(
            "{}{}{}{}",
            "sk-",
            base62("oai-a", 20),
            "T3BlbkFJ",
            base62("oai-b", 20)
        );
        let env_secret = base62("env-parity", 24);
        let cli_secret = base62("cli-parity", 24);
        let pem_multi = private_key_block("pem-parity", "RSA ", 4).join("\n");
        let pem_single = format!(
            "{}{}{}",
            header("EC "),
            pem_body("pem-single-parity", 2).join(""),
            footer("EC ")
        );
        let pem_b64 = base64(pem_multi.as_bytes());

        let mut corpus = Vec::new();
        for (kind, secret, line) in samples() {
            corpus.push((kind, secret, line));
        }
        corpus.push((
            "aws-asia",
            asia.clone(),
            format!("AWS_ACCESS_KEY_ID={asia}"),
        ));
        corpus.push(("github-pat", pat.clone(), format!("export GH_TOKEN={pat}")));
        corpus.push((
            "openai-legacy",
            legacy_oai.clone(),
            format!("OPENAI_API_KEY={legacy_oai}"),
        ));
        corpus.push((
            "env-assignment",
            env_secret.clone(),
            format!("DATABASE_PASSWORD=\"{env_secret}\""),
        ));
        corpus.push((
            "cli-flag",
            cli_secret.clone(),
            format!("tool --api-key {cli_secret} --verbose"),
        ));
        corpus.push(("pem-multi", pem_body("pem-parity", 4)[1].clone(), pem_multi));
        corpus.push((
            "pem-single",
            pem_body("pem-single-parity", 2)[0].clone(),
            pem_single,
        ));
        corpus.push((
            "pem-b64",
            pem_b64[20..60].to_owned(),
            format!("key: {pem_b64}"),
        ));

        for (label, secret, text) in corpus {
            // Prepend clean filler lines so the fast path advances across clean
            // lines before handing off to Engine on the secret line.
            let payload = format!("clean https://example.com line\n{text}\ntrailing clean line\n");
            let via_bytes = redactor.bytes(payload.as_bytes());
            let (via_engine, count) = redact(&redactor, payload.as_bytes());
            assert!(count >= 1, "{label}: expected redaction");
            assert!(
                matches!(via_bytes, Cow::Owned(_)),
                "{label}: expected owned"
            );
            assert_eq!(via_bytes.as_ref(), via_engine.as_slice(), "{label}");
            let rendered = String::from_utf8(via_engine).unwrap();
            assert!(!rendered.contains(&secret), "{label}: secret leaked");
            assert!(rendered.contains("[redacted:"), "{label}: missing marker");
            // Idempotent zero-alloc borrow on already-redacted text.
            assert!(
                matches!(redactor.text(&rendered), Cow::Borrowed(_)),
                "{label}"
            );
        }
    }

    #[test]
    fn dotted_and_hyphenated_keyword_spellings_redact_across_all_paths() {
        let redactor = redactor();
        let sample = format!("{}{}", "K9xM2pQ7", "rS4tV8wZ");
        let generated = base62("dotted-hyphenated-keywords", 20);
        let cases = [
            (
                "pass-phrase-assign",
                &sample,
                format!("pass-phrase={sample}"),
            ),
            (
                "pass-dot-phrase-assign",
                &generated,
                format!("pass.phrase={generated}"),
            ),
            (
                "cli-pass-phrase",
                &sample,
                format!("tool --pass-phrase {sample} --verbose"),
            ),
            (
                "access-dot-key",
                &generated,
                format!("access.key={generated}"),
            ),
            (
                "private-dot-key",
                &generated,
                format!("private.key={generated}"),
            ),
            (
                "uppercase-pass-phrase",
                &sample,
                format!("PASS-PHRASE={sample}"),
            ),
        ];

        for (label, secret, line) in cases {
            assert!(
                PREFILTER.is_match(line.as_bytes()),
                "{label}: PREFILTER missed `{line}`"
            );
            assert_ne!(
                candidate_rules(line.as_bytes()),
                0,
                "{label}: candidate_rules returned 0 for `{line}`"
            );
            let payload = format!("clean prelude\n{line}\nclean epilogue\n");
            let via_bytes = redactor.bytes(payload.as_bytes());
            let (via_engine, count) = redact(&redactor, payload.as_bytes());
            assert_eq!(count, 1, "{label}: expected 1 redaction");
            assert_eq!(via_bytes.as_ref(), via_engine.as_slice(), "{label}");
            let rendered = String::from_utf8(via_engine).unwrap();
            assert!(
                !rendered.contains(secret.as_str()),
                "{label}: secret leaked in `{rendered}`"
            );
            assert!(
                rendered.contains("[redacted:secret:"),
                "{label}: expected secret marker in `{rendered}`"
            );
        }
        // Re-redacting a URL whose credential was already replaced must stay idempotent.
        let already = "git+https://[redacted:github-token:01be]@evil.example/repo.git";
        assert_eq!(redactor.text(already).as_ref(), already);
    }

    #[test]
    fn colors_inside_a_trigger_do_not_hide_a_secret() {
        let redactor = redactor();
        let github = format!("{}{}", "gh", "p_") + &base62("colored-trigger", 36);
        let value = base62("colored-keyword", 22) + "7q";
        // What `grep --color=always ghp` and `rg --color=always ghp` print, and a
        // keyword that colors split.
        let lines = [
            format!("bot \x1b[01;31m\x1b[Kghp\x1b[m\x1b[K{}\n", &github[3..]),
            format!("bot \x1b[0m\x1b[1m\x1b[31mghp\x1b[0m{}\n", &github[3..]),
            format!("\x1b[1mpass\x1b[0mword={value}\n"),
        ];
        for line in &lines {
            let (output, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{shown:?}");
            assert!(
                !shown.contains(&github[4..]) && !shown.contains(&value),
                "{shown:?}"
            );
            assert_eq!(
                redactor.bytes(line.as_bytes()).as_ref(),
                shown.as_bytes(),
                "{line:?}"
            );
        }
        let stream = format!("clean\n{}tail\n", lines.concat());
        let (output, count) = redact(&redactor, stream.as_bytes());
        assert_eq!(count, 3);
        assert_eq!(
            redactor.bytes(stream.as_bytes()).as_ref(),
            output.as_slice()
        );
        // Colored text with no secret keeps its bytes.
        let plain = b"\x1b[1mghp\x1b[0m_ is a prefix\n";
        assert_eq!(redact(&redactor, plain).0, plain);
        assert!(matches!(redactor.bytes(plain), Cow::Borrowed(_)));
    }

    #[test]
    fn a_key_body_that_ends_at_its_footer_without_a_header_is_hidden() {
        let redactor = redactor();
        let mut lines = pem_body("tail", 20);
        lines[19].truncate(20);
        let footer = footer("");
        let tail = format!("{}\n{footer}\n", lines.join("\n"));
        // OpenSSH wraps its body at 70 columns.
        let openssh: Vec<String> = base64(base62("openssh", 900).as_bytes())
            .as_bytes()
            .chunks(70)
            .map(|line| String::from_utf8(line.to_vec()).unwrap())
            .collect();
        let numbered: String = format!("{}\n{footer}\n", lines.join("\n"))
            .lines()
            .enumerate()
            .map(|(n, line)| format!("{:>6}\t{line}\n", n + 30))
            .collect();
        let inputs = [
            tail.clone(),
            tail.replace('\n', "\r\n"),
            format!("$ tail key.pem\n{tail}$ \n"),
            numbered,
            format!(
                "{}\n{}END OPENSSH PRIVATE KEY-----\n",
                openssh.join("\n"),
                "-----"
            ),
        ];
        for input in &inputs {
            let (output, count) = redact(&redactor, input.as_bytes());
            let shown = String::from_utf8(output).unwrap();
            assert_eq!(count, 1, "{shown}");
            assert!(
                lines
                    .iter()
                    .chain(&openssh)
                    .all(|line| !shown.contains(&line[..line.len().min(16)])),
                "{shown}"
            );
            assert!(shown.contains("[redacted:private-key:"), "{shown}");
            assert!(shown.contains("PRIVATE KEY-----"), "{shown}");
            assert_eq!(shown.lines().count(), input.lines().count(), "{shown}");
            assert_eq!(redactor.bytes(input.as_bytes()).as_ref(), shown.as_bytes());
            // Fed a few bytes at a time, as a pipe delivers it.
            let mut engine = Engine::new(&redactor, WINDOW, HOLD);
            let mut streamed = Vec::new();
            for chunk in input.as_bytes().chunks(7) {
                engine.feed(chunk, &mut streamed);
            }
            engine.finish(&mut streamed);
            assert_eq!(String::from_utf8(streamed).unwrap(), shown);
        }
        // Wrapped base64 of a key is held like body until a line ends it, and still
        // comes out in order when that line belongs to no block.
        let encoded = wrapped("held", 64);
        let full: Vec<&str> = encoded.lines().filter(|line| line.len() == 64).collect();
        let input = format!("{}\n--\nafter\n", full.join("\n"));
        let (output, count) = redact(&redactor, input.as_bytes());
        let shown = String::from_utf8(output).unwrap();
        assert_eq!(count, 1, "{shown}");
        assert!(shown.starts_with("[redacted:private-key:"), "{shown}");
        assert!(shown.ends_with("\n--\nafter\n"), "{shown}");
        assert_eq!(shown.lines().count(), input.lines().count());
        assert_eq!(redactor.bytes(input.as_bytes()).as_ref(), shown.as_bytes());
        // Byte by byte, every line ends in `end_line` rather than in a bulk block.
        for size in [1, 7] {
            let mut engine = Engine::new(&redactor, WINDOW, HOLD);
            let mut streamed = Vec::new();
            for chunk in input.as_bytes().chunks(size) {
                engine.feed(chunk, &mut streamed);
            }
            engine.finish(&mut streamed);
            assert_eq!(String::from_utf8(streamed).unwrap(), shown, "{size}");
        }
        // Lines that do not run up to a private key footer stay.
        let body = lines.join("\n");
        for input in [
            format!("{body}\n{}END CERTIFICATE-----\n", "-----"),
            format!("{body}\nnot a footer\n"),
            format!("{body}\n\n{footer}\n"),
            format!("ok\n{footer}\n"),
            format!("{body}\n"),
        ] {
            assert_eq!(
                redact(&redactor, input.as_bytes()),
                (input.clone().into_bytes(), 0)
            );
            assert!(matches!(redactor.bytes(input.as_bytes()), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn modern_vendor_rules_env_keywords_and_query_param_boundaries() {
        let redactor = redactor();

        // 1. Additional vendor prefix variants (Supabase sb_secret_, Vercel vck_/vca_/vercel_,
        //    DigitalOcean doo_/dor_, Tailscale api/client, Doppler pt/ct/sa, PlanetScale pw/oauth,
        //    Databricks without suffix).
        let variants = [
            (
                "supabase-key",
                format!("{}{}", "sb_", "secret_") + &base62("sb-sec", 24),
            ),
            (
                "vercel-token",
                format!("{}{}", "vc", "k_") + &base62("vck", 24),
            ),
            (
                "vercel-token",
                format!("{}{}", "vc", "a_") + &base62("vca", 24),
            ),
            (
                "vercel-token",
                format!("{}{}", "ver", "cel_") + &base62("vercel-long", 24),
            ),
            (
                "digitalocean-token",
                format!("{}{}", "doo_", "v1_") + &hex_lower("do-oauth", 64),
            ),
            (
                "digitalocean-token",
                format!("{}{}", "dor_", "v1_") + &hex_lower("do-refresh", 64),
            ),
            (
                "tailscale-key",
                format!("{}{}", "tskey-", "api-") + &base62("ts-api", 18),
            ),
            (
                "tailscale-key",
                format!("{}{}", "tskey-", "client-") + &base62("ts-client", 18),
            ),
            (
                "doppler-token",
                format!("{}{}", "dp.", "pt.") + &base62("dp-pt", 42),
            ),
            (
                "doppler-token",
                format!("{}{}", "dp.", "ct.") + &base62("dp-ct", 42),
            ),
            (
                "doppler-token",
                format!("{}{}", "dp.", "sa.") + &base62("dp-sa", 42),
            ),
            (
                "planetscale-token",
                format!("{}{}", "pscale_", "pw_") + &base62("ps-pw", 34),
            ),
            (
                "planetscale-token",
                format!("{}{}", "pscale_", "oauth_") + &base62("ps-oauth", 34),
            ),
            (
                "databricks-token",
                format!("{}{}", "da", "pi") + &hex_lower("dapi-nosuffix", 32),
            ),
        ];
        for (kind, secret) in variants {
            let line = format!("value={secret}\n");
            let (out, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{kind}: {shown}");
            assert!(shown.contains(&format!("[redacted:{kind}:")), "{shown}");
            assert!(!shown.contains(&secret), "{shown}");
            // Fast path matches streaming Engine byte-for-byte.
            assert_eq!(redactor.bytes(line.as_bytes()).as_ref(), shown.as_bytes());
        }

        // Verify u64 bitmask exercises rules at indices >= 32 (Doppler=32, PlanetScale=33,
        // Age=34, generic=38, CLI=39).
        let age = format!("{}{}", "AGE-SECRET-", "KEY-1") + &age_bech32("u64-bit", 58);
        assert_ne!(candidate_rules(age.as_bytes()) & (1u64 << 34), 0);
        // Normal code containing short substrings (`cio`, `dapi`, `fw_`, `dp.`) stays untouched.
        for clean in [
            "import asyncio; asyncio.run(main()) # precious suspicious spacious\n",
            "let fw_update_status = dp.table[0]; // dapi_client_config\n",
            "const r8_register = vcp_short;\n",
            "SIGNING_KEY=alllowercaseletterswithoutanydigitsoruppercase\n",
            "MASTER_KEY=ALLUPPERCASELETTERSWITHOUTANYDIGITSORLOWER\n",
            "ENCRYPTION_KEY=config/keys/master-encryption.pem\n",
        ] {
            let (out, count) = redact(&redactor, clean.as_bytes());
            assert_eq!(
                count,
                0,
                "false positive on: {clean:?} -> {:?}",
                String::from_utf8_lossy(&out)
            );
            assert!(
                matches!(redactor.bytes(clean.as_bytes()), Cow::Borrowed(_)),
                "{clean:?}"
            );
        }
        assert_eq!(
            candidate_rules(b"import asyncio; # suspiciously precious sociology"),
            0
        );

        // 2. Extended `.env` secret keywords (signing_key, encryption_key, master_key,
        //    service_role_key, auth_key) redact high-entropy values while obeying Round 14.
        let secret = base62("env-keywords", 24);
        for key_name in [
            "SIGNING_KEY",
            "signing-key",
            "signing.key",
            "signingkey",
            "ENCRYPTION_KEY",
            "encryption-key",
            "MASTER_KEY",
            "master.key",
            "SUPABASE_SERVICE_ROLE_KEY",
            "service-role-key",
            "service.role.key",
            "AUTH_KEY",
            "auth-key",
            "authkey",
        ] {
            let line = format!("{key_name}={secret}\n");
            let (out, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{key_name}: {shown}");
            assert!(shown.contains("[redacted:secret:"), "{key_name}: {shown}");
            assert!(!shown.contains(&secret), "{key_name}: {shown}");
            assert_eq!(redactor.bytes(line.as_bytes()).as_ref(), shown.as_bytes());
        }

        // 3. URL query-param over-redaction fix: unquoted `?key=` and `&key=` stop
        //    before `&` so trailing non-secret query params stay visible and multiple
        //    secret query params redact independently.
        let s1 = base62("query-secret-1", 22);
        let s2 = base62("query-secret-2", 22);
        let m1 = String::from_utf8(redactor.marker("secret", s1.as_bytes())).unwrap();
        let m2 = String::from_utf8(redactor.marker("secret", s2.as_bytes())).unwrap();

        let cases = [
            (
                format!("https://api.example.com/v1/items?api_key={s1}&limit=50&format=json\n"),
                format!("https://api.example.com/v1/items?api_key={m1}&limit=50&format=json\n"),
                1u64,
            ),
            (
                format!("https://api.example.com/v1?page=1&token={s1}&limit=50&format=json\n"),
                format!("https://api.example.com/v1?page=1&token={m1}&limit=50&format=json\n"),
                1u64,
            ),
            (
                format!(
                    "https://api.example.com/v1?access_token={s1}&client_secret={s2}&limit=50\n"
                ),
                format!(
                    "https://api.example.com/v1?access_token={m1}&client_secret={m2}&limit=50\n"
                ),
                2u64,
            ),
            (
                format!("https://api.example.com/v1?token=short&api_key={s1}&limit=50\n"),
                format!("https://api.example.com/v1?token=short&api_key={m1}&limit=50\n"),
                1u64,
            ),
            (
                format!("curl \"https://api.example.com/v1?api_key={s1}&limit=50\"\n"),
                format!("curl \"https://api.example.com/v1?api_key={m1}&limit=50\"\n"),
                1u64,
            ),
            (
                format!("token_url=https://h/?token={s1}&format=json\n"),
                format!("token_url=https://h/?token={m1}&format=json\n"),
                1u64,
            ),
        ];
        for (input, expected, expected_count) in cases {
            let (out, count) = redact(&redactor, input.as_bytes());
            assert_eq!(count, expected_count, "{input}");
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{input}");
            assert_eq!(
                redactor.bytes(input.as_bytes()).as_ref(),
                expected.as_bytes(),
                "{input}"
            );
        }

        // Non-query-param password containing `&` still redacts in full.
        let pw_with_amp = format!("{}&{}", &s1[..8], &s1[8..]);
        let env_line = format!("PASSWORD={pw_with_amp} next\n");
        let (out, count) = redact(&redactor, env_line.as_bytes());
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(count, 1, "{shown}");
        assert!(shown.ends_with("] next\n"), "{shown}");
        assert!(!shown.contains(&s1[8..]), "{shown}");
    }

    #[test]
    fn wave22_vendor_variants_and_prefilter_never_misses_a_rule_match() {
        let redactor = redactor();

        // 1. All multi-prefix variants of new & extended rules redact cleanly.
        let variants = [
            (
                "gitlab-token",
                format!("{}{}", "glim", "t-") + &base62("gl-imt", 25),
            ),
            (
                "gitlab-token",
                format!("{}{}ab_{}", "glcb", "t-", base62("gl-cbt", 22)),
            ),
            (
                "vault-token",
                format!("{}{}", "hv", "b.") + &base62("vault-batch", 36),
            ),
            (
                "vault-token",
                format!("{}{}", "hv", "r.") + &base62("vault-recovery", 28),
            ),
            (
                "shopify-token",
                format!("{}{}", "shpc", "a_") + &hex_lower("shop-ca", 32).to_ascii_uppercase(),
            ),
            (
                "shopify-token",
                format!("{}{}", "shpp", "a_") + &hex_lower("shop-pa", 32),
            ),
            (
                "shopify-token",
                format!("{}{}", "shps", "s_") + &hex_lower("shop-ss", 32),
            ),
            (
                "flyio-token",
                format!("{}{}+/=", "fm", "2_") + &base62("fly-macaroon", 44),
            ),
            (
                "cloudflare-token",
                format!("{}{}", "cfa", "t_") + &base62("cf-account", 40),
            ),
            (
                "grafana-token",
                format!(
                    "{}{}{}",
                    "gl",
                    "c_",
                    base64(br#"{"o":"123456","n":"stack-prod-writer-key","k":"9z8y7x6w"}"#)
                ),
            ),
            (
                "grafana-token",
                format!("{}{}_{}", "gls", "a_", base62("grafana-sa", 32))
                    + &hex_lower("grafana-crc", 8),
            ),
            (
                "postman-key",
                format!(
                    "{}{}-{}-{}",
                    "PM",
                    "AK",
                    hex_lower("pm-upper-a", 24).to_ascii_uppercase(),
                    hex_lower("pm-upper-b", 34).to_ascii_uppercase()
                ),
            ),
        ];
        for (kind, secret) in &variants {
            let line = format!("value={secret}\n");
            let (out, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{kind}: {shown}");
            assert!(shown.contains(&format!("[redacted:{kind}:")), "{shown}");
            assert!(!shown.contains(secret.as_str()), "{shown}");
            assert_eq!(redactor.bytes(line.as_bytes()).as_ref(), shown.as_bytes());
        }

        // 2. Zero-false-positive guards for public keys, code identifiers & short prefixes.
        let posthog_public = format!("{}{}", "ph", "c_") + &base62("posthog-public-key", 43);
        let negatives = [
            format!("NEXT_PUBLIC_POSTHOG_KEY={posthog_public}\n"),
            "let re_match = re_compile(r\"^pattern$\");\n".to_owned(),
            "fn before_anything_changes_in_the_workspace() {}\n".to_owned(),
            "fn share_worktree_index_configuration() {}\n".to_owned(),
            "fn re_validate_something_with_underscores_here() {}\n".to_owned(),
            "extern \"C\" { fn napi_create_string_utf8_with_length_helper(); }\n".to_owned(),
            "let x = napi_define_properties_for_module_exports;\n".to_owned(),
            "const SHORT = \"hvs.short_token\";\n".to_owned(),
            "const BAD_HEX = \"shpat_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\";\n".to_owned(),
            "let fo1_short = \"cfut_short\";\n".to_owned(),
            "let glc_short = \"glsa_short\";\n".to_owned(),
            "let ntn_short = \"PMAK-short\";\n".to_owned(),
            format!("let embedded = \"myphx_{}\";\n", base62("no-boundary", 40)),
            format!(
                "let embedded = \"myre_{}_{}\";\n",
                base62("nb-a", 8),
                base62("nb-b", 24)
            ),
        ];
        for line in &negatives {
            let (out, count) = redact(&redactor, line.as_bytes());
            assert_eq!(
                count,
                0,
                "false positive on {line:?} -> {:?}",
                String::from_utf8_lossy(&out)
            );
            assert!(
                matches!(redactor.bytes(line.as_bytes()), Cow::Borrowed(_)),
                "{line:?}"
            );
        }
        // Fast-path prefilter returns 0 on common `re_` and `napi_` code identifiers.
        assert_eq!(
            candidate_rules(b"fn before_anything_changes_in_the_workspace() {}"),
            0
        );
        assert_eq!(candidate_rules(b"let re_match = re_compile(pattern);"), 0);
        assert_eq!(
            candidate_rules(b"extern \"C\" { fn napi_create_string_utf8_with_length(); }"),
            0
        );

        // 3. Exhaustive prefilter soundness check across EVERY rule in SPECS (0..SPECS.len()):
        //    every rule has a witness that hits PREFILTER, its exact bit in candidate_rules
        //    (both full-line and mid-line slice), and its compiled regex.
        let pem_single = format!(
            "{}{}{}",
            header("RSA "),
            pem_body("sound-single", 2).join(""),
            footer("RSA ")
        );
        let pem_open = format!("{}{}", header("EC "), pem_body("sound-open", 2).join(""));
        let pem_b64 = base64(
            private_key_block("sound-b64", "RSA ", 3)
                .join("\n")
                .as_bytes(),
        );
        let bearer_only = format!("Bearer {}", base62("sound-bearer", 24));
        let cli_flag = format!("cli --password {}", base62("sound-cli", 24));

        let mut all_lines: Vec<String> = samples().into_iter().map(|(_, _, line)| line).collect();
        all_lines.extend(variants.iter().map(|(_, secret)| format!("v={secret}")));
        all_lines.extend(negatives.iter().cloned());
        all_lines.extend([pem_single, pem_open, pem_b64, bearer_only, cli_flag]);

        let mut covered = 0u64;
        for line in &all_lines {
            let bytes = line.as_bytes();
            let mask = candidate_rules(bytes);
            for (idx, spec) in SPECS.iter().enumerate() {
                if let Some(m) = rule(idx).re.find(bytes) {
                    covered |= 1u64 << idx;
                    assert!(
                        PREFILTER.is_match(bytes),
                        "PREFILTER missed rule {idx} ({}) on `{line}`",
                        spec.kind
                    );
                    assert_ne!(
                        mask & (1u64 << idx),
                        0,
                        "candidate_rules missed rule {idx} ({}) on `{line}`",
                        spec.kind
                    );
                    // Also check mid-line slice starting directly at the regex match.
                    let slice = &bytes[m.start()..];
                    assert_ne!(
                        candidate_rules(slice) & (1u64 << idx),
                        0,
                        "candidate_rules missed mid-line slice for rule {idx} ({}) on `{}`",
                        spec.kind,
                        String::from_utf8_lossy(slice)
                    );
                }
            }
        }
        let all_bits = if SPECS.len() == 64 {
            u64::MAX
        } else {
            (1u64 << SPECS.len()) - 1
        };
        assert_eq!(
            covered,
            all_bits,
            "uncovered rule bits: {:#066b}",
            all_bits & !covered
        );
    }

    #[test]
    fn wave28_vendor_rules_basic_auth_doppler_env_and_streaming_boundaries() {
        let redactor = redactor();
        assert_eq!(SPECS.len(), 60);

        // 1. Multi-variant positives for Wave 28 vendor rules, Doppler env-slug
        //    service tokens, Age secret keys, and HTTP Basic / Proxy-Authorization.
        let sentry_user = format!("{}{}", "sntr", "yu_") + &hex_lower("sentry-user", 64);
        let docker_oat = format!("{}{}", "dckr_", "oat_") + &base62("docker-oat", 27);
        let langsmith_sk = format!(
            "{}{}{}_{}",
            "lsv2_",
            "sk_",
            hex_lower("ls-sk-a", 32),
            hex_lower("ls-sk-b", 10)
        );
        let doppler_env = format!("{}{}prd.{}", "dp.", "st.", base62("doppler-prd", 43));
        let doppler_env_hyphen = format!(
            "{}{}prod-us_1.{}",
            "dp.",
            "st.",
            base62("doppler-prod-us", 43)
        );
        let basic_cred = base64(format!("svc_user:{}", base62("basic-pw", 18)).as_bytes());
        let proxy_cred = base64(format!("proxy_bot:{}", base62("proxy-pw", 18)).as_bytes());
        let age_secret =
            format!("{}{}", "AGE-SECRET-", "KEY-1") + &age_bech32("age-stream-test", 58);

        let positives: Vec<(&str, &str, String)> = vec![
            (
                "sentry-token",
                &sentry_user,
                format!("SENTRY_TOKEN={sentry_user}\n"),
            ),
            (
                "docker-token",
                &docker_oat,
                format!("DOCKER_ORG_TOKEN={docker_oat}\n"),
            ),
            (
                "langsmith-key",
                &langsmith_sk,
                format!("LANGCHAIN_API_KEY={langsmith_sk}\n"),
            ),
            (
                "doppler-token",
                &doppler_env,
                format!("DOPPLER_TOKEN={doppler_env}\n"),
            ),
            (
                "doppler-token",
                &doppler_env_hyphen,
                format!("DOPPLER_TOKEN={doppler_env_hyphen}\n"),
            ),
            (
                "authorization",
                &basic_cred,
                format!("Authorization: Basic {basic_cred}\n"),
            ),
            (
                "authorization",
                &proxy_cred,
                format!("Proxy-Authorization: Basic {proxy_cred}\n"),
            ),
            (
                "authorization",
                &basic_cred,
                format!(r#"{{"headers":{{"Authorization":"Basic {basic_cred}"}}}}"#) + "\n",
            ),
            (
                "age-secret-key",
                &age_secret,
                format!("export SOPS_AGE_KEY={age_secret}\n"),
            ),
        ];

        for (kind, secret, line) in &positives {
            assert!(
                PREFILTER.is_match(line.as_bytes()),
                "{kind}: prefilter missed"
            );
            assert_ne!(candidate_rules(line.as_bytes()), 0, "{kind}: mask was 0");
            let (out, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{kind}: {shown}");
            assert!(
                shown.contains(&format!("[redacted:{kind}:")),
                "{kind}: {shown}"
            );
            assert!(!shown.contains(secret), "{kind}: leaked in {shown}");
            assert_eq!(
                redactor.bytes(line.as_bytes()).as_ref(),
                shown.as_bytes(),
                "{kind}"
            );
            // Idempotent after redaction.
            assert!(
                matches!(redactor.bytes(shown.as_bytes()), Cow::Borrowed(_)),
                "{kind}"
            );
            // Streaming chunk-boundary parity at chunk sizes 1, 3, and 13.
            for chunk_size in [1, 3, 13] {
                let mut engine = Engine::new(&redactor, WINDOW, HOLD);
                let mut streamed = Vec::new();
                for chunk in line.as_bytes().chunks(chunk_size) {
                    engine.feed(chunk, &mut streamed);
                }
                engine.finish(&mut streamed);
                assert_eq!(
                    streamed,
                    shown.as_bytes(),
                    "{kind}: chunk size {chunk_size} diverged"
                );
            }
        }

        // 2. Window-boundary sweep for new vendor rules (including long 1Password and
        //    Terraform tokens crossing the hold-back cut and window boundary).
        let (window, hold) = (4096, 512);
        let filler = base62("w28-filler", 2 * window);
        let tf = format!(
            "{}.{}.{}",
            base62("tf-win-h", 14),
            concat!("atlas", "v1"),
            base62("tf-win-t", 67)
        );
        let op = format!("{}{}{}", "ops_", "eyJ", base62("op-win", 120));
        let sentry_org = format!("{}{}", "sntr", "ys_") + &base62("sentry-win", 64);
        let gocspx = format!("{}{}", "GOC", "SPX-") + &base62("gocspx-win", 28);
        for offset in (window - hold - 120..window + 120).step_by(19) {
            for token in [&tf, &op, &sentry_org, &gocspx, &doppler_env, &age_secret] {
                let line = format!("{} {} {}\n", &filler[..offset], token, &filler[offset..]);
                let (expected, count) = redact(&redactor, line.as_bytes());
                assert_eq!(count, 1, "offset {offset} token prefix {}", &token[..6]);
                assert_eq!(
                    windowed(&redactor, line.as_bytes(), window, hold),
                    expected,
                    "windowed diverged at offset {offset}"
                );
            }
        }

        // 3. Zero false positives on short/malformed/non-secret lookalikes.
        let negatives = [
            "Basic authentication is enabled by default\n".to_owned(),
            "Authorization: Basic ${BASIC_TOKEN}\n".to_owned(),
            "Authorization: Basic short\n".to_owned(),
            "const SENTRY_PREFIX = \"sntrys_short\";\n".to_owned(),
            "const SENTRY_BAD = \"sntryu_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\";\n".to_owned(),
            "let gocspx_stub = \"GOCSPX-short_placeholder\";\n".to_owned(),
            "let docker_doc = \"dckr_pat_short\";\n".to_owned(),
            "let tf_doc = \"short.atlasv1.too_short\";\n".to_owned(),
            "let op_doc = \"ops_eyJshort\";\n".to_owned(),
            "let pul_word = \"pul-not-hex-characters-at-all-here-1234567890\";\n".to_owned(),
            format!("let embedded = \"mypul-{}\";\n", hex_lower("nb-pul", 40)),
            "let pcsk_doc = \"pcsk_short\";\n".to_owned(),
            format!("let embedded = \"mypcsk_{}\";\n", base62("nb-pcsk", 60)),
            "let ls_doc = \"lsv2_pt_short_1234\";\n".to_owned(),
            "let dp_doc = \"dp.st.prd.short\";\n".to_owned(),
            "let age_pub = \"age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p\";\n".to_owned(),
        ];
        for line in &negatives {
            let (out, count) = redact(&redactor, line.as_bytes());
            assert_eq!(
                count,
                0,
                "false positive on {line:?} -> {:?}",
                String::from_utf8_lossy(&out)
            );
            assert!(
                matches!(redactor.bytes(line.as_bytes()), Cow::Borrowed(_)),
                "{line:?}"
            );
        }
        // Public Age recipient keys (`age1...`) and prose mentioning Basic auth hit 0 rules.
        assert_eq!(
            candidate_rules(b"age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p"),
            0
        );
        assert_eq!(
            candidate_rules(b"Basic authentication is enabled by default"),
            0
        );
    }

    #[test]
    fn wave31_pem_variants_url_encoded_query_params_and_authorization_edge_cases() {
        let redactor = redactor();
        assert_eq!(SPECS.len(), 60);
        assert!(redactor.fingerprint().starts_with("r8-"));

        // 1. All 5 multi-line PEM private key types: OpenSSH, PGP (with Version,
        //    Comment with apostrophe, Charset, blank line, and =XXXX CRC-24),
        //    PKCS#8 ENCRYPTED, EC (with Proc-Type/DEK-Info), and RSA (encrypted).
        let openssh_body = pem_body("w31-openssh", 4);
        let openssh_multi = format!(
            "{}BEGIN OPENSSH PRIVATE KEY-----\n{}\n{}END OPENSSH PRIVATE KEY-----\n",
            "-----",
            openssh_body.join("\n"),
            "-----"
        );
        let pgp_body = pem_body("w31-pgp", 4);
        let pgp_multi = format!(
            "{}BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG v2\nComment: Alice's release key\nCharset: UTF-8\n\n{}\n=aB3d\n{}END PGP PRIVATE KEY BLOCK-----\n",
            "-----",
            pgp_body.join("\n"),
            "-----"
        );
        let enc_body = pem_body("w31-encrypted", 3);
        let enc_multi = format!(
            "{}BEGIN ENCRYPTED PRIVATE KEY-----\n{}\n{}END ENCRYPTED PRIVATE KEY-----\n",
            "-----",
            enc_body.join("\n"),
            "-----"
        );
        let ec_body = pem_body("w31-ec", 3);
        let ec_multi = format!(
            "{}BEGIN EC PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,1A2B3C4D5E6F7A8B9C0D1E2F3A4B5C6D\n\n{}\n{}END EC PRIVATE KEY-----\n",
            "-----",
            ec_body.join("\n"),
            "-----"
        );
        let rsa_body = pem_body("w31-rsa", 3);
        let rsa_multi = format!(
            "{}BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,AABBCCDDEEFF00112233445566778899\n\n{}\n{}END RSA PRIVATE KEY-----\n",
            "-----",
            rsa_body.join("\n"),
            "-----"
        );

        for (name, pem, body_lines) in [
            ("openssh", &openssh_multi, &openssh_body),
            ("pgp", &pgp_multi, &pgp_body),
            ("encrypted", &enc_multi, &enc_body),
            ("ec", &ec_multi, &ec_body),
            ("rsa", &rsa_multi, &rsa_body),
        ] {
            let (out, count) = redact(&redactor, pem.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{name}: {shown}");
            assert!(shown.contains("[redacted:private-key:"), "{name}: {shown}");
            assert_eq!(
                shown.lines().count(),
                pem.lines().count(),
                "{name}: line count changed"
            );
            for line in body_lines {
                assert!(
                    !shown.contains(&line[..16]),
                    "{name}: key material leaked in {shown}"
                );
            }
            assert!(!shown.contains("DEK-Info"), "{name}: DEK-Info leaked");
            assert!(!shown.contains("=aB3d"), "{name}: PGP CRC leaked");
            assert_eq!(
                redactor.bytes(pem.as_bytes()).as_ref(),
                shown.as_bytes(),
                "{name}: bytes() diverged"
            );
            assert!(
                matches!(redactor.bytes(shown.as_bytes()), Cow::Borrowed(_)),
                "{name}: not idempotent"
            );
            // Byte-by-byte streaming parity.
            let mut engine = Engine::new(&redactor, WINDOW, HOLD);
            let mut streamed = Vec::new();
            for chunk in pem.as_bytes().chunks(7) {
                engine.feed(chunk, &mut streamed);
            }
            engine.finish(&mut streamed);
            assert_eq!(streamed, shown.as_bytes(), "{name}: chunk=7 diverged");
        }

        // Single-line JSON-escaped encrypted RSA & PGP private keys with armor headers!
        let json_rsa = format!(
            r#"{{"key":"{}BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,1A2B3C4D\n\n{}\n{}END RSA PRIVATE KEY-----"}}"#,
            "-----",
            rsa_body.join(r"\n"),
            "-----"
        ) + "\n";
        let json_pgp = format!(
            r#"{{"pgp":"{}BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG v2\nCharset: UTF-8\n\n{}\n=aB3d\n{}END PGP PRIVATE KEY BLOCK-----"}}"#,
            "-----",
            pgp_body.join(r"\n"),
            "-----"
        ) + "\n";
        for (name, line, sample) in [
            ("json-rsa-enc", &json_rsa, &rsa_body[0][..16]),
            ("json-pgp", &json_pgp, &pgp_body[0][..16]),
        ] {
            let (out, count) = redact(&redactor, line.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{name}: {shown}");
            assert!(shown.contains("[redacted:private-key:"), "{name}: {shown}");
            assert!(!shown.contains(sample), "{name}: leaked in {shown}");
            assert_eq!(redactor.bytes(line.as_bytes()).as_ref(), shown.as_bytes());
        }

        // Header-only armor stub with NO base64 material must NOT trigger false positive.
        let header_only = format!(
            "{}BEGIN PGP PRIVATE KEY BLOCK-----\\nVersion: GnuPG v2\\nComment: long comment text without key material at all\\n{}END PGP PRIVATE KEY BLOCK-----\n",
            "-----", "-----"
        );
        assert_eq!(redact(&redactor, header_only.as_bytes()).1, 0);

        // Tailed PGP private key without header (short final base64 line + `=XXXX` CRC-24).
        let mut pgp_tail_lines = pem_body("w31-pgp-tail", 4);
        pgp_tail_lines[3].truncate(12);
        let pgp_tailed = format!(
            "$ tail key.asc\n{}\n=xY9Z\n{}END PGP PRIVATE KEY BLOCK-----\n",
            pgp_tail_lines.join("\n"),
            "-----"
        );
        let (out, count) = redact(&redactor, pgp_tailed.as_bytes());
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(count, 1, "pgp tail: {shown}");
        assert!(shown.contains("[redacted:private-key:"), "{shown}");
        assert!(!shown.contains(&pgp_tail_lines[0][..16]), "{shown}");
        assert!(!shown.contains(&pgp_tail_lines[3]), "{shown}");
        assert!(!shown.contains("=xY9Z"), "{shown}");
        assert_eq!(
            redactor.bytes(pgp_tailed.as_bytes()).as_ref(),
            shown.as_bytes()
        );

        // 2. URL-encoded & query-param credentials (`#fragment`, `%2F`/`%2B`/`%3D`,
        //    nested URL-encoded `?next=https%3A%2F%2F...%3Fapi_key%3D...%26limit%3D50`).
        let s1 = base62("w31-qp-1", 22);
        let s2 = base62("w31-qp-2", 22);
        let m1 = String::from_utf8(redactor.marker("secret", s1.as_bytes())).unwrap();
        let m2 = String::from_utf8(redactor.marker("secret", s2.as_bytes())).unwrap();
        let pct_val = format!("{}%2F{}%2B{}%3D", &s1[..8], &s1[8..16], &s1[16..]);
        let m_pct = String::from_utf8(redactor.marker("secret", pct_val.as_bytes())).unwrap();

        let query_cases = [
            (
                format!("https://api.example.com/v1?access_token={s1}#dashboard\n"),
                format!("https://api.example.com/v1?access_token={m1}#dashboard\n"),
                1u64,
            ),
            (
                format!("https://api.example.com/v1?api_key={pct_val}&limit=50\n"),
                format!("https://api.example.com/v1?api_key={m_pct}&limit=50\n"),
                1u64,
            ),
            (
                format!(
                    "https://auth.example.com/login?foo=1&next=https%3A%2F%2Fapp.example.com%2Fv1%3Fapi_key%3D{s1}%26access_token%3D{s2}%26limit%3D50\n"
                ),
                format!(
                    "https://auth.example.com/login?foo=1&next=https%3A%2F%2Fapp.example.com%2Fv1%3Fapi_key%3D{m1}%26access_token%3D{m2}%26limit%3D50\n"
                ),
                2u64,
            ),
            (
                format!(
                    "https://auth.example.com/cb?redirect=https%3A%2F%2Fapp%3Fapi_key%3D{s1}%23top\n"
                ),
                format!(
                    "https://auth.example.com/cb?redirect=https%3A%2F%2Fapp%3Fapi_key%3D{m1}%23top\n"
                ),
                1u64,
            ),
            (
                format!(
                    r#"{{"url":"https://api.example.com/v1?page=1\u0026access_token={s1}\u0026limit=50"}}"#
                ) + "\n",
                format!(
                    r#"{{"url":"https://api.example.com/v1?page=1\u0026access_token={m1}\u0026limit=50"}}"#
                ) + "\n",
                1u64,
            ),
        ];
        for (input, expected, expected_count) in query_cases {
            let (out, count) = redact(&redactor, input.as_bytes());
            assert_eq!(count, expected_count, "{input}");
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{input}");
            assert_eq!(
                redactor.bytes(input.as_bytes()).as_ref(),
                expected.as_bytes(),
                "{input}"
            );
        }

        // 3. `Authorization: Basic` / `Bearer` edge cases (CGI/WSGI `HTTP_AUTHORIZATION`,
        //    `HTTP_PROXY_AUTHORIZATION`, `X-Authorization`, trailing sentence `.`,
        //    short 8-char Basic creds, and zero-FP negatives).
        let basic_long = base64(format!("svc_bot:{}", base62("w31-basic", 16)).as_bytes());
        let basic_8 = "YTpiMTIz"; // base64("a:b123") = 8 bytes
        let bearer_hex = hex_lower("w31-bearer-hex", 32);
        let auth_cases = [
            (
                format!("HTTP_AUTHORIZATION=Basic {basic_long}\n"),
                basic_long.as_str(),
                "",
            ),
            (
                format!("HTTP_PROXY_AUTHORIZATION=\"Basic {basic_long}\"\n"),
                basic_long.as_str(),
                "\"\n",
            ),
            (format!("X-Authorization: Basic {basic_8}\n"), basic_8, "\n"),
            (
                format!("Sent Authorization: Basic {basic_long}.\n"),
                basic_long.as_str(),
                ".\n",
            ),
            (
                format!("token header: Bearer {bearer_hex}.\n"),
                bearer_hex.as_str(),
                ".\n",
            ),
        ];
        for (input, secret, expected_suffix) in auth_cases {
            let (out, count) = redact(&redactor, input.as_bytes());
            let shown = String::from_utf8(out).unwrap();
            assert_eq!(count, 1, "{input} -> {shown}");
            assert!(shown.contains("[redacted:authorization:"), "{shown}");
            assert!(!shown.contains(secret), "{shown}");
            if !expected_suffix.is_empty() {
                assert!(shown.ends_with(expected_suffix), "{shown:?}");
            }
            assert_eq!(
                redactor.bytes(input.as_bytes()).as_ref(),
                shown.as_bytes(),
                "{input}"
            );
        }

        // Negative controls for Authorization edge cases (0 false positives).
        for clean in [
            "Authorization: Basic short...\n",
            "HTTP_AUTHORIZATION=Basic ${CREDS}\n",
            "Bearer placeholder_token_123456\n",
        ] {
            let (out, count) = redact(&redactor, clean.as_bytes());
            assert_eq!(
                count,
                0,
                "false positive on {clean:?} -> {:?}",
                String::from_utf8_lossy(&out)
            );
            assert!(matches!(redactor.bytes(clean.as_bytes()), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn wave33_utf8_boundaries_crlf_bare_cr_streaming_and_zero_fp_hardening() {
        let redactor = redactor();
        assert_eq!(RULES_VERSION, "8");
        assert!(SPECS.len() <= 64);

        // 1. UTF-8 multibyte boundary safety across 2-, 3-, and 4-byte scalars
        //    adjacent to secrets, under 1/2/3/5/13-byte streaming chunks and
        //    tight window/hold cuts.
        let gh = format!("{}{}", "gh", "p_") + &base62("w33-utf8-gh", 36);
        let secret = base62("w33-utf8-sec", 22);
        let utf8_line = format!("café 日本語 🚀 トークン:{gh} — password={secret} 完了✨\n");
        let (expected_utf8, count) = redact(&redactor, utf8_line.as_bytes());
        assert_eq!(count, 2);
        let shown_utf8 = String::from_utf8(expected_utf8.clone()).expect("valid UTF-8");
        assert!(
            shown_utf8.contains("café 日本語 🚀 トークン:[redacted:github-token:"),
            "{shown_utf8}"
        );
        assert!(
            shown_utf8.contains("password=[redacted:secret:"),
            "{shown_utf8}"
        );
        assert!(shown_utf8.ends_with(" 完了✨\n"), "{shown_utf8}");
        assert!(!shown_utf8.contains(&gh) && !shown_utf8.contains(&secret));
        assert_eq!(redactor.text(&utf8_line).as_ref(), shown_utf8);
        for chunk_size in [1, 2, 3, 5, 13] {
            let mut engine = Engine::new(&redactor, WINDOW, HOLD);
            let mut streamed = Vec::new();
            for chunk in utf8_line.as_bytes().chunks(chunk_size) {
                engine.feed(chunk, &mut streamed);
            }
            engine.finish(&mut streamed);
            assert_eq!(streamed, expected_utf8, "utf8 chunk={chunk_size} diverged");
        }

        // Long multibyte UTF-8 line crossing window and hold-back boundaries.
        let (window, hold) = (512, 128);
        let pad_before = "あé🚀".repeat(70); // 70 * 9 = 630 bytes (> window)
        let pad_after = "中ü🎉".repeat(60);
        let long_utf8 = format!("{pad_before} {gh} {pad_after} token={secret} {pad_after}\n");
        let (expected_long, long_count) = redact(&redactor, long_utf8.as_bytes());
        assert_eq!(long_count, 2);
        let windowed_long = windowed(&redactor, long_utf8.as_bytes(), window, hold);
        assert_eq!(windowed_long, expected_long);
        let windowed_str = String::from_utf8(windowed_long).expect("windowed valid UTF-8");
        assert!(!windowed_str.contains(&gh) && !windowed_str.contains(&secret));
        assert!(windowed_str.starts_with(&pad_before));

        // 2. `\r\n` (CRLF) and bare `\r` streaming consistency across chunk sizes
        //    (including splits right between `\r` and `\n` and CR-only spinners).
        let pem_crlf = format!(
            "before\r\n{}BEGIN RSA PRIVATE KEY-----\r\n{}\r\n{}END RSA PRIVATE KEY-----\r\nafter token={secret}\r\n",
            "-----",
            pem_body("w33-crlf-pem", 3).join("\r\n"),
            "-----"
        );
        let bare_cr_nl = format!("loading 10%\rtoken={secret}\rloading 50%\r{gh}\rdone 100%\n");
        let bare_cr_eof = format!("step 1\rtoken={secret}\r");
        for (name, sample, expected_hits) in [
            ("pem-crlf", pem_crlf.as_str(), 2u64),
            ("bare-cr-nl", bare_cr_nl.as_str(), 2u64),
            ("bare-cr-eof", bare_cr_eof.as_str(), 1u64),
        ] {
            let (expected, hits) = redact(&redactor, sample.as_bytes());
            assert_eq!(hits, expected_hits, "{name}");
            let expected_str = String::from_utf8(expected.clone()).unwrap();
            assert!(
                !expected_str.contains(&secret) && !expected_str.contains(&gh),
                "{name}"
            );
            assert_eq!(
                redactor.bytes(sample.as_bytes()).as_ref(),
                expected.as_slice(),
                "{name}"
            );
            for chunk_size in [1, 2, 3, 7, 13] {
                let mut engine = Engine::new(&redactor, WINDOW, HOLD);
                let mut streamed = Vec::new();
                for chunk in sample.as_bytes().chunks(chunk_size) {
                    engine.feed(chunk, &mut streamed);
                }
                engine.finish(&mut streamed);
                assert_eq!(streamed, expected, "{name}: chunk={chunk_size} diverged");
            }
        }
        // Long bare-CR spinner stream exceeding window with no `\n`.
        let cr_spinner = format!(
            "{}token={secret}\r{}",
            "Downloading 01%\r".repeat(50),
            "Downloading 99%\r".repeat(50)
        );
        let (expected_cr, cr_hits) = redact(&redactor, cr_spinner.as_bytes());
        assert_eq!(cr_hits, 1);
        assert_eq!(
            windowed(&redactor, cr_spinner.as_bytes(), 512, 128),
            expected_cr
        );

        // 3. Zero false positives on ordinary Rust, SQL, URLs, UUIDs, and SHA-256 hashes.
        let sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let negatives = [
            // Rust
            format!("let commit_sha = \"{sha256}\";\n"),
            format!("let token_sha256 = \"{sha256}\";\n"),
            format!("let secret_digest = \"{sha256}\";\n"),
            format!("let token_id = \"{uuid}\";\n"),
            format!("let api_key_id = Uuid::parse_str(\"{uuid}\")?;\n"),
            "fn verify_token(token: &AuthToken2, secret: Option<SecretKey>) -> Result<bool> {\n"
                .to_owned(),
            // SQL
            format!(
                "SELECT id, status FROM sessions WHERE token_id = '{uuid}' AND active = true;\n"
            ),
            format!("UPDATE api_keys SET revoked_at = NOW() WHERE api_key_id = '{uuid}';\n"),
            format!("INSERT INTO blobs (token_checksum) VALUES ('{sha256}');\n"),
            format!("SELECT * FROM artifacts WHERE secret_sha256 = '{sha256}';\n"),
            // URLs (no embedded password)
            format!("https://api.example.com:8443/v1/users/alice@example.com?id={uuid}\n"),
            format!("https://registry.example.com/v2/app/manifests/sha256:{sha256}\n"),
            format!("oci://ghcr.io/acme/service:v1.2.3@sha256:{sha256}\n"),
            "https://user@github.com/acme/repo.git\n".to_owned(),
            format!("https://auth.example.com/oauth?client_id={uuid}&token_type=bearer\n"),
            // Bare UUIDs and SHA-256 hashes
            format!("request_id={uuid} trace={uuid}\n"),
            format!("sha256 {sha256}  target/release/justless\n"),
        ];
        for line in &negatives {
            let (out, hits) = redact(&redactor, line.as_bytes());
            assert_eq!(
                hits,
                0,
                "false positive on {line:?} -> {:?}",
                String::from_utf8_lossy(&out)
            );
            assert!(matches!(redactor.bytes(line.as_bytes()), Cow::Borrowed(_)));
        }

        // Positive controls: `SECRET_KEY=<sha256>` and a non-UUID secret in
        // `token_id=<random>` MUST still redact.
        for line in [
            format!("SECRET_KEY={sha256}\n"),
            format!("token_id={secret}\n"),
        ] {
            let (out, hits) = redact(&redactor, line.as_bytes());
            assert_eq!(hits, 1, "expected redaction on {line:?}");
            let shown = String::from_utf8(out).unwrap();
            assert!(shown.contains("[redacted:secret:"), "{shown}");
        }

        // 4. Dropped/missing salt key file gracefully falls back to unhashed markers
        //    without panicking or failing.
        let tmp = tempfile::tempdir().unwrap();
        let dropped_key = tmp.path().join(".justless/redact.key");
        drop(tmp);
        let fallback = Redactor::build(&[], KeySource::File(dropped_key)).unwrap();
        let probe = format!("GITHUB_TOKEN={gh}\n");
        let fallback_out = fallback.text(&probe);
        assert_eq!(
            fallback_out.as_ref(),
            "GITHUB_TOKEN=[redacted:github-token]\n"
        );
    }
}
