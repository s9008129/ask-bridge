use base64::{Engine as _, engine::general_purpose};
use clap::{ArgAction, CommandFactory, Parser, Subcommand, ValueEnum};
use fs2::FileExt;
use mcp_cli::{McpClient, McpConnection, ServerConfig, StdioClient};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, IsTerminal, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

const ASK_BRIDGE_CHROME_MARKER: &str = "--ask-bridge-instance";
const ISOLATED_NEW_TAB_CAPABILITY: &str = "isolated_new_tab_v1";
const VERIFIED_FILE_UPLOAD_CAPABILITY: &str = "verified_file_upload_v1";
const VERIFIED_MIXED_ATTACHMENT_CAPABILITY: &str = "verified_mixed_attachment_upload_v1";
const VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY: &str = "verified_image_response_completion_v1";
const VERIFIED_MODEL_SELECTION_CAPABILITY: &str = "verified_model_selection_v1";
const VERIFIED_MODEL_SELECTION_V2_CAPABILITY: &str = "verified_model_selection_v2";
const VERIFIED_MODEL_SELECTION_V3_CAPABILITY: &str = "verified_model_selection_v3";
const VERIFIED_MODEL_SELECTION_V4_CAPABILITY: &str = "verified_model_selection_v4";
const VERIFIED_MODEL_SELECTION_V5_CAPABILITY: &str = "verified_model_selection_v5";
const VERIFIED_MODEL_SELECTION_V6_CAPABILITY: &str = "verified_model_selection_v6";
const VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY: &str = "verified_prompt_submission_outcome_v1";
const VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY: &str = "verified_text_response_backend_v1";
const VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY: &str = "verified_logical_turn_image_v1";
const VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY: &str = "verified_gemini_image_workflow_v1";
const VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY: &str =
    "verified_gemini_full_size_image_download_v1";
pub(crate) const GEMINI_LIVE_PHASE0B_VERIFIED: bool = true;
const STRUCTURED_FAILURE_DIAGNOSTICS_CAPABILITY: &str = "structured_failure_diagnostics_v1";
const BACKGROUND_ISOLATED_TAB_CAPABILITY: &str = "background_isolated_tab_v1";
const BACKGROUND_LAUNCH_ISOLATION_CAPABILITY: &str = "background_launch_isolation_v1";
const BACKGROUND_LOGIN_LAUNCH_CAPABILITY: &str = "background_login_launch_v1";
const SESSION_RECEIPT_SCHEMA_VERSION: u8 = 2;
const AUTH_FAILURE_STAGE: &str = "auth";
const GEMINI_AUTH_FAILURE_CODE: &str = "GEMINI_AUTH_NOT_CONFIRMED";
const CHATGPT_AUTH_FAILURE_CODE: &str = "CHATGPT_AUTH_NOT_CONFIRMED";
const ATTACHMENT_VERIFICATION_FAILURE_CODE: &str = "ATTACHMENT_VERIFICATION_FAILED";
const MODEL_SELECTION_FAILURE_CODE: &str = "CHATGPT_MODEL_SELECTION_FAILED";
const GEMINI_MODEL_SELECTION_FAILURE_CODE: &str = "GEMINI_MODEL_SELECTION_FAILED";
const MODEL_SELECTION_FAILURE_STAGE: &str = "model_selection";
const PROMPT_SUBMISSION_FAILURE_STAGE: &str = "prompt_submission";
const PROMPT_SUBMISSION_PRECLICK_FAILURE_CODE: &str = "PROMPT_SUBMISSION_PRECLICK_FAILED";
const PROMPT_SUBMISSION_UNKNOWN_FAILURE_CODE: &str = "PROMPT_SUBMISSION_STATE_UNKNOWN";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StructuredDiagnosticCode {
    LeaseUnavailable,
    RuntimePreflightFailed,
    ChromeStartFailed,
    ProviderTabFailed,
    McpTransportFailed,
    SessionReceiptFailed,
    UnclassifiedFailure,
}

impl StructuredDiagnosticCode {
    #[cfg(test)]
    const ALL: [Self; 7] = [
        Self::LeaseUnavailable,
        Self::RuntimePreflightFailed,
        Self::ChromeStartFailed,
        Self::ProviderTabFailed,
        Self::McpTransportFailed,
        Self::SessionReceiptFailed,
        Self::UnclassifiedFailure,
    ];

    fn token(self) -> &'static str {
        match self {
            Self::LeaseUnavailable => "lease_unavailable",
            Self::RuntimePreflightFailed => "runtime_preflight_failed",
            Self::ChromeStartFailed => "chrome_start_failed",
            Self::ProviderTabFailed => "provider_tab_failed",
            Self::McpTransportFailed => "mcp_transport_failed",
            Self::SessionReceiptFailed => "session_receipt_failed",
            Self::UnclassifiedFailure => "unclassified_failure",
        }
    }

    fn stage(self) -> &'static str {
        match self {
            Self::LeaseUnavailable => "lease",
            Self::RuntimePreflightFailed => "runtime_preflight",
            Self::ChromeStartFailed => "chrome_start",
            Self::ProviderTabFailed => "provider_tab",
            Self::McpTransportFailed => "mcp_transport",
            Self::SessionReceiptFailed => "session_receipt",
            Self::UnclassifiedFailure => "unclassified",
        }
    }
}

static STRUCTURED_DIAGNOSTIC_EMITTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SESSION_RECEIPT_CREATED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn format_structured_diagnostic(code: StructuredDiagnosticCode) -> String {
    format!(
        "ASK_BRIDGE_DIAGNOSTIC v1 code={} stage={}",
        code.token(),
        code.stage()
    )
}

fn emit_structured_diagnostic(code: StructuredDiagnosticCode) {
    if STRUCTURED_DIAGNOSTIC_EMITTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
    {
        eprintln!("{}", format_structured_diagnostic(code));
    }
}

fn diagnostic_for_boundary(
    default: StructuredDiagnosticCode,
    message: &str,
) -> StructuredDiagnosticCode {
    if mcp_error_is_transport(message) {
        StructuredDiagnosticCode::McpTransportFailed
    } else {
        default
    }
}

fn fallback_structured_diagnostic(
    message: &str,
    receipt_created: bool,
) -> Option<StructuredDiagnosticCode> {
    if receipt_created {
        return None;
    }
    Some(if mcp_error_is_transport(message) {
        StructuredDiagnosticCode::McpTransportFailed
    } else {
        StructuredDiagnosticCode::UnclassifiedFailure
    })
}

const ATTACHMENT_VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
/// Dynamic attachment verification timeout scaled by the number of files.
/// ChatGPT renders file tiles progressively; with 4 files (e.g. repair
/// requests) the 60-second base is not enough for all tiles to appear and
/// stabilise.  Each file gets an additional 15 seconds of headroom.
fn attachment_verify_timeout_for_count(count: usize) -> Duration {
    Duration::from_secs(ATTACHMENT_VERIFY_TIMEOUT.as_secs() + (count as u64 * 15))
}
const ATTACHMENT_VERIFY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const ATTACHMENT_REQUIRED_STABLE_PROBES: usize = 2;
const RESPONSE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const RESPONSE_REQUIRED_STABLE_PROBES: usize = 3;
const GEMINI_IMAGE_TEXT_ONLY_STALL_PROBES: usize = 90;
/// Minimum text content length (in bytes of trimmed textContent) for a text
/// response to be considered complete.  ChatGPT sometimes shows short
/// processing-status text (e.g. "Reading Schema For JSON Deck Plan
/// Validation", ~44 bytes) while the Stop button briefly disappears during
/// attachment processing.  Without this gate the stability tracker would
/// declare the response complete and copy the status text instead of the
/// real response.
const MINIMUM_TEXT_RESPONSE_BYTES: usize = 200;
const GENERATED_IMAGE_MIN_DIMENSION: u32 = 256;

/// Shared JS helper: collapse the raw provider message nodes into logical
/// turns before any count or content decision.
///
/// `assistant_selector()` intentionally matches more than one DOM node for a
/// single assistant answer: since 2026-10 ChatGPT renders the
/// `generated-image-gallery` message as a *sibling* of the keyed assistant
/// unit inside the same turn.  Counting raw nodes made the identity tracker
/// observe two assistants after one answer (`assistant_count_changed`,
/// fail-closed) and made the image download read the empty keyed shell
/// instead of the gallery.
///
/// Every matched node is grouped by its closest logical turn scope
/// (`[data-turn-key]` — the virtualized turn wrapper — then the turn-key,
/// turn-id and legacy turn markers, finally the node itself).  One logical
/// turn is therefore counted once, its content nodes are all considered, and
/// two genuinely distinct turns still count as two so the fail-closed
/// identity gate keeps its meaning.  Providers without those attributes
/// (Gemini/Claude) keep the previous node-per-message behaviour.
const CANONICAL_TURN_GROUP_JS: &str = r#"
            const turnGroups = (selector) => {
                const groups = new Map();
                const ordered = [];
                for (const node of Array.from(document.querySelectorAll(selector))) {
                    const scope = node.closest('[data-turn-key]') ||
                        node.closest('[data-content-search-turn-key]') ||
                        node.closest('[data-turn-id]') ||
                        node;
                    let group = groups.get(scope);
                    if (!group) {
                        group = { scope, nodes: [] };
                        groups.set(scope, group);
                        ordered.push(group);
                    }
                    group.nodes.push(node);
                }
                return ordered;
            };
"#;

/// Shared JS helper: the semantic identity of one canonical turn group.
/// Must stay identical between the response probe and the image download so
/// the verified identity can be re-checked before and after the download.
const TURN_IDENTITY_JS: &str = r#"
            const turnIdentity = (group) => {
                const nodes = group ? group.nodes : [];
                const fallback = nodes.length > 0 ? nodes[nodes.length - 1] : null;
                const scope = group ? group.scope : null;
                const turn = scope
                    ? (scope.closest('section[data-turn="assistant"][data-turn-id]') ||
                        scope.closest('[data-turn="assistant"][data-turn-id]') ||
                        scope.closest('[data-turn-key]') ||
                        scope.closest('[data-response-id]') ||
                        scope)
                    : null;
                const turnId = (turn
                    ? (turn.getAttribute('data-turn-id') ||
                        turn.getAttribute('data-turn-key') ||
                        turn.getAttribute('data-response-id') ||
                        (turn.tagName && turn.tagName.toLowerCase() === 'model-response'
                            ? (turn.getAttribute('id') || '')
                            : ''))
                    : '') ||
                    (fallback ? (fallback.getAttribute('data-chatgpt-selection-message-id') || fallback.getAttribute('data-response-id') || '') : '') ||
                    '';
                let artifactIds = turn
                    ? Array.from(turn.querySelectorAll('[id^="image-"]'))
                        .map((element) => element.id)
                        .filter(Boolean)
                        .filter((id, index, all) => all.indexOf(id) === index)
                        .sort()
                    : [];
                if (artifactIds.length === 0 && turn && (turn.tagName && turn.tagName.toLowerCase() === 'model-response' || turn.closest('model-response'))) {
                    artifactIds = Array.from(turn.querySelectorAll('[data-response-id], generated-image, single-image'))
                        .map((element) => element.getAttribute('id') || element.getAttribute('data-response-id') || element.tagName.toLowerCase())
                        .filter(Boolean)
                        .filter((id, index, all) => all.indexOf(id) === index)
                        .sort();
                }
                return { turnId, artifactIds };
            };
"#;

/// Cadence (in DOM-probe ticks) of the ChatGPT backend conversation probe.
/// Text and image waits use separate cadences because image generation can
/// stay active for minutes, while the DOM already exposes its completion and
/// failure states.  The backend probe is a full same-origin HTTP round-trip.
const BACKEND_RESPONSE_POLL_TICKS: usize = 4;
const BACKEND_IMAGE_RESPONSE_POLL_TICKS: usize = 20;
const BACKEND_IMAGE_TEXT_ONLY_REQUIRED_POLLS: usize = 3;
/// Abort a single backend conversation fetch after this long so one slow
/// request can never stall the response wait loop.
const BACKEND_RESPONSE_FETCH_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginState {
    LoggedIn,
    LoggedOut,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct LoginSignals {
    account: bool,
    auth_control: bool,
    auth_path: bool,
    composer: bool,
    stable: bool,
}

impl LoginSignals {
    fn state(self, provider: Provider) -> LoginState {
        if self.auth_path {
            LoginState::LoggedOut
        } else if provider == Provider::Gemini {
            if self.account && self.composer && !self.auth_control && self.stable {
                LoginState::LoggedIn
            } else if !self.stable {
                LoginState::Unknown
            } else if self.auth_control && !self.account {
                LoginState::LoggedOut
            } else {
                LoginState::Unknown
            }
        } else if self.account {
            LoginState::LoggedIn
        } else if !self.stable {
            LoginState::Unknown
        } else if self.auth_control {
            LoginState::LoggedOut
        } else {
            LoginState::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Provider {
    #[value(name = "chatgpt")]
    ChatGpt,
    #[value(name = "gemini")]
    Gemini,
    #[value(name = "claude")]
    Claude,
}

impl Provider {
    fn from_config_value(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chatgpt" | "chat-gpt" | "chat_gpt" => Some(Provider::ChatGpt),
            "gemini" => Some(Provider::Gemini),
            "claude" | "claude-ai" | "claude_ai" | "claudeai" => Some(Provider::Claude),
            _ => None,
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Provider::ChatGpt => "ChatGPT",
            Provider::Gemini => "Gemini",
            Provider::Claude => "Claude",
        }
    }

    fn home_url(self) -> &'static str {
        match self {
            Provider::ChatGpt => "https://chatgpt.com/",
            Provider::Gemini => "https://gemini.google.com/app",
            Provider::Claude => "https://claude.ai/new",
        }
    }

    fn owns_url(self, url: &str) -> bool {
        match self {
            Provider::ChatGpt => url.contains("chatgpt.com"),
            Provider::Gemini => url.contains("gemini.google.com"),
            Provider::Claude => url.contains("claude.ai"),
        }
    }

    fn from_url(url: &str) -> Option<Self> {
        [Provider::ChatGpt, Provider::Gemini, Provider::Claude]
            .into_iter()
            .find(|provider| provider.owns_url(url))
    }

    fn ready_check_js(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r#"() => {
                if (document.readyState !== 'complete' || !document.body) return false;
                const hasAuthButton = Array.from(document.querySelectorAll('a, button'))
                    .some((el) => el.getClientRects().length > 0 &&
                        /^(log in|login|sign in|sign up|登入|登錄|登录|註冊|注册|免費註冊)$/i.test(
                            (el.getAttribute('aria-label') || el.textContent || '').trim()
                        )
                    );
                return Boolean(
                    document.querySelector('[data-composer-markdown][contenteditable="true"]') ||
                    document.querySelector('#prompt-textarea') ||
                    document.querySelector('[data-testid="composer-text-input"]') ||
                    document.querySelector('[role="textbox"][contenteditable="true"]') ||
                    document.querySelector('[data-testid="login-form"]') ||
                    /\/(auth|login|signup)(\/|$)/i.test(window.location.pathname) ||
                    document.querySelector('[data-testid="profile-button"]') ||
                    document.querySelector('button[aria-label*="個人檔案"]') ||
                    hasAuthButton
                );
            }"#
            }
            Provider::Gemini => {
                r#"() => {
                    return document.querySelector('div[role="textbox"][aria-label*="Gemini"]') !== null ||
                           document.querySelector('rich-textarea [contenteditable="true"]') !== null ||
                           document.querySelector('.ql-editor[contenteditable="true"]') !== null ||
                           document.querySelector('a[href*="accounts.google.com"]') !== null ||
                           /Sign in|登入/.test(document.body.innerText || '');
                }"#
            }
            Provider::Claude => {
                r#"() => {
                    return document.querySelector('div[contenteditable="true"][data-testid="chat-input"]') !== null ||
                           document.querySelector('div[contenteditable="true"].ProseMirror') !== null ||
                           document.querySelector('[data-testid="login-with-google"]') !== null ||
                           window.location.pathname.startsWith('/login') ||
                           /Sign in|登入/.test(document.body.innerText || '');
                }"#
            }
        }
    }

    fn login_signals_js(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r#"async () => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' &&
                            style.visibility !== 'hidden' &&
                            style.opacity !== '0' &&
                            rect.width > 0 &&
                            rect.height > 0;
                    };

                    const textFor = (el) => [
                        el.getAttribute('aria-label'),
                        el.getAttribute('title'),
                        el.textContent
                    ].filter(Boolean).join(' ').trim();

                    const firstVisible = (selectors) => {
                        for (const selector of selectors) {
                            const match = Array.from(document.querySelectorAll(selector))
                                .find((candidate) => isVisible(candidate));
                            if (match) return match;
                        }
                        return null;
                    };

                    const readSignals = () => {
                        const visibleAuthButton = Array.from(document.querySelectorAll('a, button'))
                            .some((el) => {
                                if (!isVisible(el)) return false;
                                const text = textFor(el);
                                return /^(log in|login|sign in|sign up|登入|登錄|登录|註冊|注册)$/i.test(text);
                            });

                        const composer = firstVisible([
                            '[data-composer-markdown][contenteditable="true"]',
                            '#prompt-textarea',
                            '[data-testid="composer-text-input"]',
                            'textarea[placeholder*="Message"]',
                            'textarea[placeholder*="訊息"]',
                            '[contenteditable="true"]'
                        ]);

                        const accountMenu = firstVisible([
                            '[data-testid="profile-button"]',
                            '[data-testid="account-menu-button"]',
                            '[data-testid="user-menu-button"]',
                            'button[aria-label*="Profile"]',
                            'button[aria-label*="profile"]',
                            'button[aria-label*="Account"]',
                            'button[aria-label*="account"]',
                            'button[aria-label*="User"]',
                            'button[aria-label*="user"]',
                            'button[aria-label*="帳戶"]',
                            'button[aria-label*="個人檔案"]',
                            'button[aria-label*="个人资料"]',
                            'button[aria-label*="使用者"]',
                            'button[aria-label*="設定檔"]'
                        ]);

                        return {
                            account: isVisible(accountMenu),
                            auth_control: Boolean(visibleAuthButton),
                            auth_path: /\/(auth|login|signup)(\/|$)/i.test(window.location.pathname),
                            composer: isVisible(composer)
                        };
                    };

                    let signals = readSignals();
                    let signature = JSON.stringify(signals);
                    const startedAt = Date.now();
                    let stableSince = startedAt;
                    let stable = false;
                    const earliestDecision = startedAt + 2000;
                    const deadline = Date.now() + 5000;
                    while (!signals.account && !signals.auth_path && Date.now() < deadline) {
                        await new Promise((resolve) => setTimeout(resolve, 250));
                        const nextSignals = readSignals();
                        const nextSignature = JSON.stringify(nextSignals);
                        if (nextSignature !== signature) {
                            signature = nextSignature;
                            stableSince = Date.now();
                        }
                        signals = nextSignals;
                        if (Date.now() >= earliestDecision && Date.now() - stableSince >= 750) {
                            stable = true;
                            break;
                        }
                    }

                    return { ...signals, stable };
                }"#
            }
            Provider::Gemini => {
                concat!(
                    "async () => {\nconst module = undefined;\n",
                    include_str!("gemini_login_probe.js"),
                    "\nreturn await probeGeminiLoginStability();\n}"
                )
            }
            Provider::Claude => {
                r#"() => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' &&
                            style.visibility !== 'hidden' &&
                            style.opacity !== '0' &&
                            rect.width > 0 &&
                            rect.height > 0;
                    };
                    const composer = document.querySelector('div[contenteditable="true"][data-testid="chat-input"]') ||
                        document.querySelector('div[contenteditable="true"].ProseMirror');
                    const account = document.querySelector('[data-testid="user-menu-button"]') ||
                        document.querySelector('button[aria-label*="User menu"]') ||
                        document.querySelector('button[aria-label*="Account"]');
                    const signIn = document.querySelector('[data-testid="login-with-google"]') ||
                        Array.from(document.querySelectorAll('a, button'))
                            .find((el) => isVisible(el) && /^(log in|login|sign in|sign up|登入|註冊)$/i.test([
                                    el.getAttribute('aria-label'),
                                    el.textContent
                                ].filter(Boolean).join(' ').trim()));
                    const authPath = /^\/(login|signup|magic-link)(\/|$)/i.test(window.location.pathname);
                    return {
                        account: isVisible(account),
                        auth_control: Boolean(signIn),
                        auth_path: authPath,
                        composer: Boolean(composer)
                    };
                }"#
            }
        }
    }

    fn assistant_selector(self) -> &'static str {
        match self {
            // The current ChatGPT transcript exposes a keyed assistant unit.
            // Keep the older turn/role markers as fallbacks, excluding a
            // legacy wrapper when it contains the current keyed unit so one
            // response is never counted twice.  Image answers are rendered as
            // a generated-image canvas message that never receives a keyed
            // assistant unit, so the generated-image message wrapper counts as
            // the assistant turn while staying out of keyed and user scopes.
            Provider::ChatGpt => {
                r##"[data-chatgpt-search-unit-key$=":assistant"], .agent-turn:not(:has([data-chatgpt-search-unit-key$=":assistant"])), [data-message-author-role="assistant"]:not(.agent-turn *):not([data-chatgpt-search-unit-key$=":assistant"]):not([data-chatgpt-search-unit-key$=":assistant"] *), [data-chatgpt-search-message-ids]:has([data-testid="generated-image-gallery"]):not([data-chatgpt-search-unit-key$=":assistant"]):not([data-chatgpt-search-unit-key$=":assistant"] *):not([data-content-search-unit-key$=":assistant"]):not([data-content-search-unit-key$=":assistant"] *):not([data-chatgpt-search-unit-key$=":user"] *):not([data-content-search-unit-key$=":user"] *)"##
            }
            Provider::Gemini => "model-response",
            Provider::Claude => ".font-claude-response",
        }
    }

    fn user_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[data-chatgpt-search-unit-key$=":user"], [data-message-author-role="user"]:not([data-chatgpt-search-unit-key$=":user"]):not([data-chatgpt-search-unit-key$=":user"] *)"##
            }
            Provider::Gemini => "user-query",
            Provider::Claude => "[data-testid=\"user-message\"], .font-user-message",
        }
    }

    fn latest_response_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => Provider::ChatGpt.assistant_selector(),
            Provider::Gemini => "model-response",
            Provider::Claude => ".font-claude-response",
        }
    }

    fn response_content_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => "",
            Provider::Gemini => {
                "message-content, .markdown, structured-content-container.model-response-text"
            }
            Provider::Claude => ".standard-markdown, .font-claude-response-body",
        }
    }

    fn composer_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "[data-composer-markdown][contenteditable=\"true\"]",
                    "#prompt-textarea",
                    "[data-testid=\"composer-text-input\"]",
                    "[role=\"textbox\"][contenteditable=\"true\"]"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "div[role=\"textbox\"][aria-label*=\"Gemini\"]",
                    "rich-textarea [contenteditable=\"true\"]",
                    ".ql-editor[contenteditable=\"true\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "div[contenteditable=\"true\"][data-testid=\"chat-input\"]",
                    "div[contenteditable=\"true\"].ProseMirror",
                    "div[aria-label*=\"Claude\"][contenteditable=\"true\"]"
                ]"#
            }
        }
    }

    fn send_button_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "form[data-chatgpt-composer] button[type=\"submit\"]",
                    "[data-testid=\"send-button\"]",
                    "#composer-submit-button",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]",
                    "button[aria-label*=\"发送\"]"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "button[aria-label=\"傳送訊息\"]",
                    "button[aria-label=\"Submit\"]",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]",
                    "button[aria-label*=\"提交\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "button[aria-label=\"Send message\"]",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]"
                ]"#
            }
        }
    }

    fn stop_button_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "[data-testid=\"stop-button\"]",
                    "#composer-stop-button",
                    "button[aria-label=\"Stop generating\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "button[aria-label=\"停止回覆\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "button[aria-label=\"Stop response\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"#
            }
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Provider::ChatGpt => write!(f, "chatgpt"),
            Provider::Gemini => write!(f, "gemini"),
            Provider::Claude => write!(f, "claude"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ChatGptAgentPrompt<'a> {
    agent_mention: &'a str,
    body: &'a str,
}

fn parse_chatgpt_agent_prompt(prompt: &str) -> Option<ChatGptAgentPrompt<'_>> {
    let rest = prompt.strip_prefix('@')?;
    let mut agent_chars = 0usize;

    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            if agent_chars == 0 || agent_chars > 10 {
                return None;
            }

            let body = rest[idx + ch.len_utf8()..].trim_start_matches(char::is_whitespace);
            if body.is_empty() {
                return None;
            }

            return Some(ChatGptAgentPrompt {
                agent_mention: &prompt[..idx + 1],
                body,
            });
        }

        agent_chars += 1;
        if agent_chars > 10 {
            return None;
        }
    }

    None
}

#[derive(Parser)]
#[command(name = "ask-bridge")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(disable_version_flag = true)]
#[command(about = "AI browser CLI - Ask ChatGPT, Gemini or Claude from your Terminal with your subscription", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// The prompt to send to the selected provider.
    /// If standard input is piped and this value is present, they are combined as:
    /// `prompt + "\\n\\n" + stdin`.
    prompt: Option<String>,

    /// AI provider to automate. Overrides ~/.config/ask-bridge/config.json.
    #[arg(long, short = 'p', value_enum, global = true)]
    provider: Option<Provider>,

    /// Run Chrome in headless mode. Defaults to true.
    #[arg(long, require_equals = true, num_args = 0..=1, default_value = "true", default_missing_value = "true")]
    headless: bool,

    /// Open isolated provider tabs in the background without bringing them to
    /// the front. Defaults to the value of --headless; this flag decouples
    /// "Chrome hidden" from "tab in background" so the two contracts stay
    /// explicit.
    #[arg(long, require_equals = true, num_args = 0..=1, default_missing_value = "true")]
    background_tab: Option<bool>,

    /// Create a brand new provider session by opening a new tab and closing old ones.
    /// This is retained for backwards compatibility and is destructive.
    #[arg(long, default_value_t = false)]
    new: bool,

    /// Create an isolated provider tab while preserving every tab that existed
    /// before this invocation. Requires a UUID session id for ownership and
    /// receipt verification.
    #[arg(long, conflicts_with = "new")]
    new_tab_preserve_existing: bool,

    /// UUID used to name and verify the isolated session receipt.
    #[arg(long, value_name = "UUID", requires = "new_tab_preserve_existing")]
    session_id: Option<String>,

    /// Print version information.
    #[arg(
        long = "version",
        short = 'v',
        short_alias = 'V',
        action = ArgAction::Version
    )]
    _version: (),

    /// Print verbose debugging status messages.
    #[arg(long, default_value_t = false)]
    verbose: bool,

    /// Write the final response in Markdown format to the specified file.
    #[arg(long, short, value_name = "FILE")]
    output: Option<String>,

    /// Write the downloaded images to the specified folder or file path.
    #[arg(long, short = 'i', value_name = "IMAGE_PATH")]
    image_output: Option<String>,

    /// Attach one or more local image files to the prompt (can be specified multiple times).
    #[arg(long = "image", value_name = "IMAGE_FILE", num_args = 1)]
    images: Vec<String>,

    /// Attach one or more local document files (PDF, Word, Excel, text, etc.) to the prompt
    /// (can be specified multiple times).
    #[arg(long = "file", value_name = "FILE", num_args = 1)]
    files: Vec<String>,

    /// Maximum time in seconds to wait for the provider response.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,

    /// Switch the provider model before sending the prompt.  Can be specified
    /// multiple times to set both the model and the reasoning level, e.g.
    /// `--model "GPT-5.5" --model "中等"`.
    /// ChatGPT examples: "GPT-5.5", "GPT-5.4", "GPT-5.3", "o3", or thinking levels such as
    /// "即時", "中等", "高" (plus English aliases such as "instant"/"medium"/"high").
    /// Thinking levels are matched
    /// against the labels the page itself announces for its reasoning control (a
    /// bounded, labeled domain of 2-8 positions); positions the page reports as
    /// upgrade-locked are never selected.  Gemini examples: "3.5 Flash",
    /// "3.1 Flash-Lite", or "3.1 Pro". Claude examples: "Sonnet", "Opus", "Haiku".
    /// Matching is case- and punctuation-insensitive.
    #[arg(long = "model", value_name = "MODEL", action = clap::ArgAction::Append)]
    model: Vec<String>,

    /// Upload and verify attachments in an isolated tab without typing or
    /// submitting a prompt.  Exits 0 on verified, non-zero on attachment
    /// failure.  Receipt prompt_submission stays not_started.
    #[arg(long = "verify-attachments-only", default_value_t = false)]
    verify_attachments_only: bool,
}

#[derive(Subcommand, Clone)]
enum Commands {
    /// Print the machine-readable capabilities of this binary.
    Capabilities {
        /// Emit a JSON capability document.
        #[arg(long)]
        json: bool,
    },
    /// Open Chrome browser, optionally navigate to a URL, and copy the latest response
    #[command(hide = true)]
    Open {
        /// Optional conversation URL to open before copying the latest response.
        url: Option<String>,
    },
    /// Retrieve the latest response from the selected provider (defaults to headless)
    #[command(hide = true)]
    Get {
        /// Optional conversation URL to fetch before copying the latest response.
        url: Option<String>,
        /// Print verbose debugging status messages.
        #[arg(long, default_value_t = false)]
        verbose: bool,
    },
    /// Open Chrome browser and wait for manual login
    Login,
    /// Verify the current provider session without sending a prompt.
    #[command(name = "session-probe")]
    SessionProbe {
        /// Emit a machine-readable authentication result.
        #[arg(long)]
        json: bool,
    },
    /// Close the managed Chrome browser instance
    Close,
    /// Set or show the global default provider used when --provider is not specified.
    Config,
    /// Reinstall ask-bridge using the recommended README installation command
    Update,
    /// Dump the current browser tab HTML for debugging
    #[command(hide = true)]
    Dump,
    /// Take a screenshot of the current browser tab for debugging
    #[command(hide = true)]
    Screenshot,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AppConfig {
    provider: Option<String>,
}

fn config_file_path() -> Result<PathBuf, String> {
    let mut config_path = home::home_dir().ok_or("Could not locate home directory")?;
    config_path.push(".config/ask-bridge/config.json");
    Ok(config_path)
}

fn ask_bridge_state_dir() -> Result<PathBuf, String> {
    let mut path = home::home_dir().ok_or("Could not locate home directory")?;
    path.push(".config/ask-bridge");
    Ok(path)
}

fn session_receipts_dir() -> Result<PathBuf, String> {
    Ok(ask_bridge_state_dir()?.join("sessions"))
}

fn session_receipt_path(session_id: &str) -> Result<PathBuf, String> {
    let session_id = validate_session_id(session_id)?;
    Ok(session_receipts_dir()?.join(format!("{}.json", session_id)))
}

fn provider_lease_path(provider: Provider) -> Result<PathBuf, String> {
    Ok(ask_bridge_state_dir()?.join(format!("{}.lease", provider)))
}

fn chrome_instance_lock_path() -> Result<PathBuf, String> {
    Ok(ask_bridge_state_dir()?
        .join("leases")
        .join("chrome-instance.flock"))
}

fn validate_session_id(value: &str) -> Result<String, String> {
    Uuid::parse_str(value)
        .map(|uuid| uuid.to_string())
        .map_err(|_| "session id 必須是有效 UUID".to_string())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AttachmentVerification {
    Pending,
    Verified,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum PromptSubmission {
    NotStarted,
    IntentRecorded,
    Submitted,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ModelSelection {
    #[default]
    NotRequested,
    Verified,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelSelectionContract {
    LegacyMenuV1,
    ReasoningSliderV1,
    ReasoningCalibratedControlV2,
    ReasoningOrderedControlV3,
    ReasoningLabeledOrderedControlV4,
    GeminiModeMenuV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReasoningEffort {
    Instant,
    Medium,
    High,
}

impl ReasoningEffort {
    fn from_label(value: &str) -> Option<Self> {
        let normalized = normalize_model_selection_label(value);
        match normalized.as_str() {
            "即時" | "即時推理" | "instant" | "fast" | "light" | "low" => Some(Self::Instant),
            "中" | "中等" | "中等推理" | "medium" | "standard" | "thinking" => {
                Some(Self::Medium)
            }
            "高" | "高推理" | "high" | "heavy" | "extended" => Some(Self::High),
            _ => None,
        }
    }
}

fn normalize_model_selection_label(value: &str) -> String {
    let mut normalized = value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric())
        .collect::<String>();
    for marker in ["currentlyselected", "已選取", "selected", "已選"] {
        if let Some(stripped) = normalized.strip_prefix(marker) {
            normalized = stripped.to_string();
        }
        if let Some(stripped) = normalized.strip_suffix(marker) {
            normalized = stripped.to_string();
        }
    }
    normalized
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelSelectionEvidence {
    CheckedStateV1,
    AccessibleLabelV1,
    BoundedOrdinalV1,
    ResolvedBoundedOrdinalV2,
    ClosedSetCalibrationV1,
    OrderedBoundedEffortV1,
    LabeledEffortPositionMapV1,
    GeminiMenuCheckedV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModelSelectionOutcome {
    pub(crate) contract: ModelSelectionContract,
    pub(crate) evidence: ModelSelectionEvidence,
    /// v5/v6 only: number of positions carrying a directly observed semantic
    /// label within the verified selection window.
    pub(crate) direct_semantic_count: Option<u8>,
    /// v6 only: span (`max - min + 1`) of the window that carried the verified
    /// selection. `None` for every legacy contract.
    pub(crate) position_count: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExpectedOutputType {
    #[default]
    Text,
    Image,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResponseCompletion {
    #[default]
    Pending,
    Completed,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ImageDownloadSource {
    FullSizeDownload,
    PreviewFallback,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResponseFailureCode {
    AssistantCountChanged,
    PageOwnershipChanged,
    PageUrlChanged,
    ResponseIdentityChanged,
    ProviderRejected,
    ResponseProbeFailed,
    ResponseTimeout,
    PromptSubmissionStateUnknown,
    ImageDownloadEmpty,
    ImageDownloadFailed,
    TextExtractionFailed,
}

impl fmt::Display for ResponseFailureCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            ResponseFailureCode::AssistantCountChanged => "assistant_count_changed",
            ResponseFailureCode::PageOwnershipChanged => "page_ownership_changed",
            ResponseFailureCode::PageUrlChanged => "page_url_changed",
            ResponseFailureCode::ResponseIdentityChanged => "response_identity_changed",
            ResponseFailureCode::ProviderRejected => "provider_rejected",
            ResponseFailureCode::ResponseProbeFailed => "response_probe_failed",
            ResponseFailureCode::ResponseTimeout => "response_timeout",
            ResponseFailureCode::PromptSubmissionStateUnknown => "prompt_submission_state_unknown",
            ResponseFailureCode::ImageDownloadEmpty => "image_download_empty",
            ResponseFailureCode::ImageDownloadFailed => "image_download_failed",
            ResponseFailureCode::TextExtractionFailed => "text_extraction_failed",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ImageDownloadError {
    ResponseIdentityChanged,
    DownloadFailed(String),
    PublishRollbackIncomplete(String),
}

impl fmt::Display for ImageDownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageDownloadError::ResponseIdentityChanged => {
                formatter.write_str("verified response identity changed before image download")
            }
            ImageDownloadError::DownloadFailed(message) => formatter.write_str(message),
            ImageDownloadError::PublishRollbackIncomplete(message) => formatter.write_str(message),
        }
    }
}

impl From<String> for ImageDownloadError {
    fn from(message: String) -> Self {
        Self::DownloadFailed(message)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct VerifiedImageCandidate {
    #[serde(alias = "artifact_id")]
    artifact_id: String,
    src: String,
    #[serde(alias = "natural_width")]
    natural_width: u64,
    #[serde(alias = "natural_height")]
    natural_height: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
struct ResponseDomProbe {
    ownership_token_matches: bool,
    provider_url_owned: bool,
    url: String,
    conversation_id: String,
    turn_id: String,
    artifact_ids: Vec<String>,
    user_count: usize,
    assistant_count: usize,
    generation_control_visible: bool,
    content_present: bool,
    content_text_length: usize,
    provider_failure_visible: bool,
    provider_failure_signature: String,
    loaded_large_image_count: usize,
    #[serde(default)]
    image_candidates: Vec<VerifiedImageCandidate>,
    dom_signature: String,
}

/// One observation of the ChatGPT conversation through the provider's own
/// backend API (``/backend-api/conversation/<id>``) instead of the client
/// DOM.
///
/// ChatGPT renders long final answers lazily through a client-side deferred
/// renderer (`DilResponseRoot`); in a background tab the shell stays empty,
/// so the DOM probe can never see the text even though the server has
/// already finished the response.  The backend API is the system of record
/// for the same message and does not depend on any renderer.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
struct BackendResponseProbe {
    ok: bool,
    reason: String,
    conversation_id: String,
    /// Real user prompts in the linear conversation branch
    /// (``author.role == "user"`` with no tool/context author name).
    user_count: usize,
    /// Logical assistant turns: messages carrying the provider's turn
    /// boundary marker ``end_turn == true``.  One ChatGPT turn expands into
    /// several assistant-role nodes (``code``, ``thoughts``,
    /// ``reasoning_recap`` and the final ``text``); only the final answer
    /// node is marked ``end_turn = true``, so raw assistant-role nodes must
    /// never be counted as turns.
    answer_count: usize,
    /// Answers that appear after the newest user prompt.  A finished turn
    /// contributes exactly one; the wait may only complete on one, and more
    /// than one fails closed as an identity change.
    answers_after_last_user: usize,
    #[serde(default)]
    has_image_after_last_user: bool,
    #[serde(default)]
    has_in_progress_after_last_user: bool,
    last_assistant_id: String,
    last_assistant_status: String,
    last_assistant_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BackendResponseDecision {
    Pending,
    Completed(String),
    Unknown(ResponseFailureCode),
}

/// Terminal outcome of the response wait loop.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ResponseWaitOutcome {
    /// The DOM tracker verified the completed response identity.
    Dom(VerifiedResponseIdentity),
    /// The provider backend reported a finished text response and supplied
    /// its text directly (no DOM rendering or clipboard involved).
    BackendText(String),
    /// The completion state is unknown; the caller must fail closed.
    Unknown(ResponseFailureCode),
}

fn response_wait_outcome(decision: ResponseTrackerDecision) -> ResponseWaitOutcome {
    match decision {
        ResponseTrackerDecision::Completed(identity) => ResponseWaitOutcome::Dom(identity),
        ResponseTrackerDecision::Unknown(code) => ResponseWaitOutcome::Unknown(code),
        ResponseTrackerDecision::Pending => {
            ResponseWaitOutcome::Unknown(ResponseFailureCode::ResponseTimeout)
        }
    }
}

/// Score a backend conversation probe against the pre-submit baseline.
///
/// The identity anchor is the linear branch itself: after submitting exactly
/// one prompt the branch may only have grown by exactly one user message,
/// and the response after that message may only contain one finished
/// logical turn.  A ChatGPT turn expands into several assistant-role nodes
/// (``code`` / ``thoughts`` / ``reasoning_recap`` / final ``text``), so the
/// answer set is counted through the provider's ``end_turn`` marker instead
/// of raw assistant-role node counts.  A second ``end_turn`` answer after
/// the newest user prompt fails closed as an identity change.
fn assess_backend_response_probe(
    probe: &BackendResponseProbe,
    initial_user_count: usize,
) -> BackendResponseDecision {
    if !probe.ok || probe.conversation_id.is_empty() {
        return BackendResponseDecision::Pending;
    }
    if probe.user_count > initial_user_count.saturating_add(1) {
        return BackendResponseDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged);
    }
    if probe.user_count < initial_user_count.saturating_add(1) {
        return BackendResponseDecision::Pending;
    }
    if probe.answers_after_last_user > 1 {
        return BackendResponseDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged);
    }
    if probe.answers_after_last_user == 0 {
        return BackendResponseDecision::Pending;
    }
    if probe.last_assistant_status != "finished_successfully" {
        return BackendResponseDecision::Pending;
    }
    if probe.last_assistant_text.trim().is_empty() {
        return BackendResponseDecision::Pending;
    }
    BackendResponseDecision::Completed(probe.last_assistant_text.clone())
}

fn is_backend_finished_text_without_image(
    probe: &BackendResponseProbe,
    initial_user_count: usize,
    dom_generating: bool,
    dom_loaded_images: usize,
) -> bool {
    probe.ok
        && !probe.conversation_id.is_empty()
        && probe.user_count == initial_user_count.saturating_add(1)
        && probe.answers_after_last_user == 1
        && probe.last_assistant_status == "finished_successfully"
        && !probe.last_assistant_text.trim().is_empty()
        && !probe.has_image_after_last_user
        && !probe.has_in_progress_after_last_user
        && !dom_generating
        && dom_loaded_images == 0
}

fn advance_backend_image_text_only_streak(
    last_assistant_id: &mut Option<String>,
    polls: &mut usize,
    eligible: bool,
    candidate_id: &str,
) {
    if !eligible {
        *last_assistant_id = None;
        *polls = 0;
        return;
    }
    if last_assistant_id.as_deref() == Some(candidate_id) {
        *polls = polls.saturating_add(1);
    } else {
        *last_assistant_id = Some(candidate_id.to_string());
        *polls = 1;
    }
}

fn should_poll_backend_for_image(
    dom_generating: bool,
    dom_loaded_images: usize,
    conversation_id: &str,
) -> bool {
    !dom_generating && dom_loaded_images == 0 && conversation_id.starts_with("conversation:")
}

fn is_backend_rate_limited_reason(reason: &str) -> bool {
    matches!(reason, "conversation_http_429" | "session_http_429")
}

fn next_backend_429_backoff(consecutive_429: u32) -> Duration {
    match consecutive_429 {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_secs(60),
        _ => Duration::from_secs(120),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedResponseIdentity {
    conversation_id: String,
    turn_id: String,
    artifact_ids: Vec<String>,
    user_count: usize,
    assistant_count: usize,
    dom_signature: String,
    image_candidates: Vec<VerifiedImageCandidate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResponseTrackerDecision {
    Pending,
    Completed(VerifiedResponseIdentity),
    Unknown(ResponseFailureCode),
}

#[derive(Debug)]
struct ResponseCompletionTracker {
    expected_output_type: ExpectedOutputType,
    initial_user_count: usize,
    initial_assistant_count: usize,
    require_non_empty_turn_identity: bool,
    response_conversation_id: Option<String>,
    response_turn_id: Option<String>,
    response_artifact_ids: Option<Vec<String>>,
    response_image_candidates: Option<Vec<VerifiedImageCandidate>>,
    stable_signature: Option<String>,
    stable_probes: usize,
    provider_failure_signature: Option<String>,
    provider_failure_probes: usize,
    text_only_stall_signature: Option<String>,
    text_only_stall_probes: usize,
    was_generating: bool,
    terminal: Option<ResponseTrackerDecision>,
}

impl ResponseCompletionTracker {
    #[cfg(test)]
    fn new(
        expected_output_type: ExpectedOutputType,
        initial_user_count: usize,
        initial_assistant_count: usize,
    ) -> Self {
        Self::new_with_identity_policy(
            expected_output_type,
            initial_user_count,
            initial_assistant_count,
            false,
        )
    }

    fn new_for_provider(
        provider: Provider,
        expected_output_type: ExpectedOutputType,
        initial_user_count: usize,
        initial_assistant_count: usize,
    ) -> Self {
        Self::new_with_identity_policy(
            expected_output_type,
            initial_user_count,
            initial_assistant_count,
            provider == Provider::Gemini,
        )
    }

    fn new_with_identity_policy(
        expected_output_type: ExpectedOutputType,
        initial_user_count: usize,
        initial_assistant_count: usize,
        require_non_empty_turn_identity: bool,
    ) -> Self {
        Self {
            expected_output_type,
            initial_user_count,
            initial_assistant_count,
            require_non_empty_turn_identity,
            response_conversation_id: None,
            response_turn_id: None,
            response_artifact_ids: None,
            response_image_candidates: None,
            stable_signature: None,
            stable_probes: 0,
            provider_failure_signature: None,
            provider_failure_probes: 0,
            text_only_stall_signature: None,
            text_only_stall_probes: 0,
            was_generating: false,
            terminal: None,
        }
    }

    fn observe(&mut self, probe: ResponseDomProbe) -> ResponseTrackerDecision {
        if let Some(decision) = &self.terminal {
            return decision.clone();
        }

        if !probe.ownership_token_matches {
            return self.finish_unknown(ResponseFailureCode::PageOwnershipChanged);
        }
        if !probe.provider_url_owned {
            return self.finish_unknown(ResponseFailureCode::PageUrlChanged);
        }
        if probe.user_count < self.initial_user_count
            || probe.user_count > self.initial_user_count.saturating_add(1)
        {
            return self.finish_unknown(ResponseFailureCode::ResponseIdentityChanged);
        }
        if probe.assistant_count < self.initial_assistant_count
            || probe.assistant_count > self.initial_assistant_count.saturating_add(1)
        {
            return self.finish_unknown(ResponseFailureCode::AssistantCountChanged);
        }
        if probe.user_count == self.initial_user_count {
            if self.response_conversation_id.is_some() {
                return self.finish_unknown(ResponseFailureCode::ResponseIdentityChanged);
            }
            self.reset_stability();
            return ResponseTrackerDecision::Pending;
        }

        // ChatGPT's composer-level rejection is rendered as a visible
        // ``role="alert"`` outside the assistant turn.  In particular the
        // "message is too long" response creates no assistant node at all, so
        // waiting for assistant_count to increase would run until timeout.
        // Require the alert marker and DOM signature to remain stable before
        // failing closed; the submitted receipt still stays ambiguous.
        if probe.provider_failure_visible
            && !probe.provider_failure_signature.is_empty()
            && probe.loaded_large_image_count == 0
            && !probe.generation_control_visible
            && probe.conversation_id.starts_with("conversation:")
            && probe.artifact_ids.is_empty()
        {
            if self.provider_failure_signature.as_deref()
                == Some(probe.provider_failure_signature.as_str())
            {
                self.provider_failure_probes = self.provider_failure_probes.saturating_add(1);
            } else {
                self.provider_failure_signature = Some(probe.provider_failure_signature.clone());
                self.provider_failure_probes = 1;
            }
            if self.provider_failure_probes >= RESPONSE_REQUIRED_STABLE_PROBES {
                return self.finish_unknown(ResponseFailureCode::ProviderRejected);
            }
            return ResponseTrackerDecision::Pending;
        }

        if probe.assistant_count == self.initial_assistant_count {
            if self.response_conversation_id.is_some() {
                return self.finish_unknown(ResponseFailureCode::AssistantCountChanged);
            }
            self.reset_stability();
            return ResponseTrackerDecision::Pending;
        }

        match (
            &self.response_conversation_id,
            probe.conversation_id.as_str(),
        ) {
            (None, "") => {}
            (None, conversation_id) => {
                self.response_conversation_id = Some(conversation_id.to_string());
            }
            (Some(current), next) if current == next => {}
            (Some(current), next)
                if current.starts_with("home:") && next.starts_with("conversation:") =>
            {
                // ChatGPT creates a conversation with history.pushState after
                // the first assistant shell appears.  The home page is not a
                // response identity; lock only once the canonical /c/<id>
                // route exists.  A later conversation-id change remains an
                // ownership failure.
                self.response_conversation_id = Some(next.to_string());
            }
            (Some(current), next)
                if current.starts_with("conversation:WEB:")
                    && next.starts_with("conversation:")
                    && !next.starts_with("conversation:WEB:") =>
            {
                // The isolated ChatGPT tab can expose a temporary WEB
                // conversation id before the server assigns the canonical
                // UUID.  Treat that one SPA replacement like the home-page
                // transition; once a real id is locked, A -> B is unknown.
                self.response_conversation_id = Some(next.to_string());
            }
            (Some(_), _) => {
                return self.finish_unknown(ResponseFailureCode::PageUrlChanged);
            }
        }

        if probe.generation_control_visible {
            // Provider UIs can briefly hide and remount Stop while the same
            // image response is transitioning from an assistant shell to its
            // loaded artifact.  It is a readiness signal, not an identity
            // signal; counts, route, ownership token and semantic anchors
            // above remain the fail-closed identity gates.
            //
            // During active generation the DOM legitimately evolves: turn_id
            // and artifact_ids change as the image artifact is created and
            // loaded.  Update the stored identity to the latest probe values
            // rather than treating the drift as a terminal identity violation.
            // The strict identity gates below only run once generation has
            // stopped, so a post-generation identity change is still caught.
            if !probe.turn_id.is_empty() {
                self.response_turn_id = Some(probe.turn_id.clone());
            }
            if !probe.artifact_ids.is_empty() {
                self.response_artifact_ids = Some(probe.artifact_ids.clone());
            }
            if !probe.image_candidates.is_empty() {
                self.response_image_candidates = Some(probe.image_candidates.clone());
            }
            self.was_generating = true;
            self.reset_stability();
            return ResponseTrackerDecision::Pending;
        }

        // When transitioning from generating to not-generating, ChatGPT
        // re-renders the response DOM (turn_id / artifact_ids may change as
        // the image artifact is finalised).  Update the stored identity once
        // to absorb this post-generation evolution, then proceed to the
        // normal stability + identity checks for subsequent probes.
        if self.was_generating {
            if !probe.turn_id.is_empty() {
                self.response_turn_id = Some(probe.turn_id.clone());
            }
            if !probe.artifact_ids.is_empty() {
                self.response_artifact_ids = Some(probe.artifact_ids.clone());
            }
            if !probe.image_candidates.is_empty() {
                self.response_image_candidates = Some(probe.image_candidates.clone());
            }
            self.was_generating = false;
        }

        if !probe.turn_id.is_empty() {
            match &self.response_turn_id {
                Some(current) if current != &probe.turn_id => {
                    return self.finish_unknown(ResponseFailureCode::ResponseIdentityChanged);
                }
                None => self.response_turn_id = Some(probe.turn_id.clone()),
                Some(_) => {}
            }
        }
        if !probe.artifact_ids.is_empty() {
            match &self.response_artifact_ids {
                Some(current) if current != &probe.artifact_ids => {
                    return self.finish_unknown(ResponseFailureCode::ResponseIdentityChanged);
                }
                None => self.response_artifact_ids = Some(probe.artifact_ids.clone()),
                Some(_) => {}
            }
        }
        if self.require_non_empty_turn_identity
            && self.expected_output_type == ExpectedOutputType::Image
            && !probe.image_candidates.is_empty()
        {
            match &self.response_image_candidates {
                Some(current) if current != &probe.image_candidates => {
                    return self.finish_unknown(ResponseFailureCode::ResponseIdentityChanged);
                }
                None => self.response_image_candidates = Some(probe.image_candidates.clone()),
                Some(_) => {}
            }
        }

        if self.require_non_empty_turn_identity {
            let has_turn_identity = !self.response_turn_id.as_deref().unwrap_or("").is_empty();
            let has_conversation_identity = self
                .response_conversation_id
                .as_deref()
                .is_some_and(|id| id.starts_with("conversation:"));
            let has_image_candidates = self.expected_output_type != ExpectedOutputType::Image
                || self
                    .response_image_candidates
                    .as_ref()
                    .is_some_and(|items| !items.is_empty());
            if has_turn_identity
                && has_conversation_identity
                && self.expected_output_type == ExpectedOutputType::Image
                && probe.loaded_large_image_count == 0
                && probe.image_candidates.is_empty()
                && !probe.generation_control_visible
                && probe.content_present
                && probe.content_text_length > 0
                && !probe.dom_signature.is_empty()
            {
                if self.text_only_stall_signature.as_deref() == Some(probe.dom_signature.as_str()) {
                    self.text_only_stall_probes = self.text_only_stall_probes.saturating_add(1);
                } else {
                    self.text_only_stall_signature = Some(probe.dom_signature.clone());
                    self.text_only_stall_probes = 1;
                }
                if self.text_only_stall_probes >= GEMINI_IMAGE_TEXT_ONLY_STALL_PROBES {
                    return self.finish_unknown(ResponseFailureCode::ProviderRejected);
                }
                return ResponseTrackerDecision::Pending;
            }
            self.text_only_stall_signature = None;
            self.text_only_stall_probes = 0;
            if !has_turn_identity || !has_conversation_identity || !has_image_candidates {
                self.reset_stability();
                return ResponseTrackerDecision::Pending;
            }
        }

        let artifact_ready = match self.expected_output_type {
            ExpectedOutputType::Text => {
                probe.content_present && probe.content_text_length >= MINIMUM_TEXT_RESPONSE_BYTES
            }
            ExpectedOutputType::Image => {
                probe.loaded_large_image_count > 0
                    && (!self.require_non_empty_turn_identity || !probe.image_candidates.is_empty())
            }
        };
        if !artifact_ready || probe.dom_signature.is_empty() {
            self.reset_stability();
            return ResponseTrackerDecision::Pending;
        }

        if self.stable_signature.as_deref() == Some(probe.dom_signature.as_str()) {
            self.stable_probes = self.stable_probes.saturating_add(1);
        } else {
            self.stable_signature = Some(probe.dom_signature.clone());
            self.stable_probes = 1;
        }

        if self.stable_probes < RESPONSE_REQUIRED_STABLE_PROBES {
            return ResponseTrackerDecision::Pending;
        }

        let decision = ResponseTrackerDecision::Completed(VerifiedResponseIdentity {
            conversation_id: self.response_conversation_id.clone().unwrap_or_default(),
            turn_id: self.response_turn_id.clone().unwrap_or_default(),
            artifact_ids: self.response_artifact_ids.clone().unwrap_or_default(),
            user_count: probe.user_count,
            assistant_count: probe.assistant_count,
            dom_signature: probe.dom_signature,
            image_candidates: self.response_image_candidates.clone().unwrap_or_default(),
        });
        self.terminal = Some(decision.clone());
        decision
    }

    fn timeout(&mut self) -> ResponseTrackerDecision {
        if let Some(decision) = &self.terminal {
            return decision.clone();
        }
        self.finish_unknown(ResponseFailureCode::ResponseTimeout)
    }

    fn finish_unknown(&mut self, code: ResponseFailureCode) -> ResponseTrackerDecision {
        let decision = ResponseTrackerDecision::Unknown(code);
        self.terminal = Some(decision.clone());
        decision
    }

    fn reset_stability(&mut self) {
        self.stable_signature = None;
        self.stable_probes = 0;
        self.provider_failure_signature = None;
        self.provider_failure_probes = 0;
        self.text_only_stall_signature = None;
        self.text_only_stall_probes = 0;
    }
}

fn enforce_download_contract(
    expected_output_type: ExpectedOutputType,
    download_result: Result<usize, ImageDownloadError>,
) -> Result<usize, ResponseFailureCode> {
    match download_result {
        Err(ImageDownloadError::ResponseIdentityChanged) => {
            Err(ResponseFailureCode::ResponseIdentityChanged)
        }
        Err(
            ImageDownloadError::DownloadFailed(_)
            | ImageDownloadError::PublishRollbackIncomplete(_),
        ) => Err(ResponseFailureCode::ImageDownloadFailed),
        Ok(0) if expected_output_type == ExpectedOutputType::Image => {
            Err(ResponseFailureCode::ImageDownloadEmpty)
        }
        Ok(downloaded) => Ok(downloaded),
    }
}

fn parse_gemini_rollback_recovery_summary(stdout: &[u8]) -> Option<String> {
    let parsed: Value = serde_json::from_slice(stdout).ok()?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(false)
        || parsed.get("error").and_then(Value::as_str) != Some("publish_rollback_incomplete")
    {
        return None;
    }

    let backups = parsed.get("remaining_backups")?.as_array()?;
    let uncleaned_targets = parsed.get("uncleaned_targets")?.as_array()?;
    let mut remaining = Vec::new();
    for item in backups {
        let item = item.as_object()?;
        let target_path = item.get("target_path")?.as_str()?;
        let backup_path = item.get("backup_path")?.as_str()?;
        if target_path.trim().is_empty() || backup_path.trim().is_empty() {
            continue;
        }
        remaining.push(format!("{backup_path} -> {target_path}"));
    }

    let mut uncleaned = Vec::new();
    for item in uncleaned_targets {
        let path = item.as_str()?;
        if !path.trim().is_empty() {
            uncleaned.push(path.to_string());
        }
    }
    if remaining.is_empty() && uncleaned.is_empty() {
        return None;
    }

    let mut summary = String::from("publish_rollback_incomplete");
    if !remaining.is_empty() {
        summary.push_str("; remaining backups: ");
        summary.push_str(&remaining.join(", "));
    }
    if !uncleaned.is_empty() {
        summary.push_str("; uncleaned targets: ");
        summary.push_str(&uncleaned.join(", "));
    }
    Some(summary)
}

const GEMINI_FULL_SIZE_FALLBACK_REASONS: [&str; 6] = [
    "button_not_found",
    "click_no_download_event",
    "download_timeout",
    "download_canceled",
    "cdp_download_behavior_unsupported",
    "full_size_integrity_failed",
];

fn extract_gemini_full_size_fallback_diagnostics(stdout: &[u8]) -> Vec<String> {
    let Ok(parsed) = serde_json::from_slice::<Value>(stdout) else {
        return Vec::new();
    };
    if parsed.get("download_source").and_then(Value::as_str) != Some("preview_fallback") {
        return Vec::new();
    }
    let Some(reasons) = parsed.get("fallback_reasons").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for value in reasons {
        let Some(reason) = value.as_str() else {
            continue;
        };
        if GEMINI_FULL_SIZE_FALLBACK_REASONS.contains(&reason) {
            let line = format!(
                "ASK_BRIDGE_DIAGNOSTIC v1 code=gemini_full_size_{} stage=image_download",
                reason
            );
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
    }
    lines
}

fn interpret_gemini_download_output(
    output: &std::process::Output,
    verbose: bool,
) -> Result<(Vec<String>, Option<ImageDownloadSource>), ImageDownloadError> {
    if output.status.code() == Some(2) {
        return Err(ImageDownloadError::ResponseIdentityChanged);
    }
    if !output.status.success() {
        if let Some(summary) = parse_gemini_rollback_recovery_summary(&output.stdout) {
            return Err(ImageDownloadError::PublishRollbackIncomplete(summary));
        }
        if verbose {
            eprintln!(
                "Gemini image download diagnostic: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        return Err(ImageDownloadError::DownloadFailed(
            "Gemini safe image download failed".to_string(),
        ));
    }

    let parsed: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        ImageDownloadError::DownloadFailed(
            "Gemini image downloader returned invalid JSON".to_string(),
        )
    })?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        if parsed.get("error").and_then(Value::as_str) == Some("response_identity_changed") {
            return Err(ImageDownloadError::ResponseIdentityChanged);
        }
        return Err(ImageDownloadError::DownloadFailed(
            "Gemini safe image download failed".to_string(),
        ));
    }
    let files = parsed
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ImageDownloadError::DownloadFailed(
                "Gemini image downloader missing files array".to_string(),
            )
        })?;
    let download_source = match parsed.get("download_source") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value == "full_size_download" => {
            Some(ImageDownloadSource::FullSizeDownload)
        }
        Some(Value::String(value)) if value == "preview_fallback" => {
            Some(ImageDownloadSource::PreviewFallback)
        }
        Some(_) => {
            return Err(ImageDownloadError::DownloadFailed(
                "Gemini image downloader returned an invalid download_source".to_string(),
            ));
        }
    };
    Ok((
        files
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        download_source,
    ))
}

fn format_verified_image_download_failure(
    code: ResponseFailureCode,
    recovery_detail: Option<&str>,
) -> String {
    match recovery_detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
    {
        Some(detail) => {
            format!("Verified image response download failed ({code}): {detail}")
        }
        None => format!("Verified image response download failed ({code})"),
    }
}

fn format_image_download_receipt_audit_failure(recovery_detail: Option<&str>) -> String {
    match recovery_detail {
        Some(detail) if !detail.trim().is_empty() => {
            format!("Image download failed, and receipt audit also failed: {detail}")
        }
        _ => "Image download failed, and receipt audit also failed".to_string(),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct SessionReceipt {
    schema_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    capability: String,
    capabilities: Vec<String>,
    attachment_verification: AttachmentVerification,
    attachment_count: usize,
    attachment_total_bytes: u64,
    prompt_submission: PromptSubmission,
    failure_code: Option<String>,
    #[serde(default)]
    model_selection: ModelSelection,
    #[serde(default)]
    model_selection_contract: Option<ModelSelectionContract>,
    #[serde(default)]
    model_selection_evidence: Option<ModelSelectionEvidence>,
    /// v5 (0..=3) and v6 (1..=position_count) verified selections only:
    /// number of positions with a directly observed semantic label. Null for
    /// other verified selections and for failed paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_selection_direct_semantic_count: Option<u8>,
    /// v6 only: span (`max - min + 1`, 2..=8) of the verified selection
    /// window. Null for every legacy contract and for failed paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_selection_position_count: Option<u8>,
    #[serde(default)]
    failure_stage: Option<String>,
    #[serde(default)]
    expected_output_type: ExpectedOutputType,
    #[serde(default)]
    response_completion: ResponseCompletion,
    #[serde(default)]
    downloaded_image_count: usize,
    #[serde(default)]
    response_failure_code: Option<ResponseFailureCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_download_source: Option<ImageDownloadSource>,
}

impl SessionReceipt {
    #[cfg(test)]
    fn new(attachment_count: usize, attachment_total_bytes: u64) -> Self {
        Self::new_for_output(
            attachment_count,
            attachment_total_bytes,
            ExpectedOutputType::Text,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn new_for_output(
        attachment_count: usize,
        attachment_total_bytes: u64,
        expected_output_type: ExpectedOutputType,
    ) -> Self {
        Self::new_for_provider_with_optional_tag(
            None,
            Provider::ChatGpt,
            attachment_count,
            attachment_total_bytes,
            expected_output_type,
            GEMINI_LIVE_PHASE0B_VERIFIED,
        )
    }

    pub(crate) fn new_for_provider(
        provider: Provider,
        attachment_count: usize,
        attachment_total_bytes: u64,
        expected_output_type: ExpectedOutputType,
    ) -> Self {
        Self::new_for_provider_with_gemini_verified(
            provider,
            attachment_count,
            attachment_total_bytes,
            expected_output_type,
            GEMINI_LIVE_PHASE0B_VERIFIED,
        )
    }

    pub(crate) fn new_for_provider_with_gemini_verified(
        provider: Provider,
        attachment_count: usize,
        attachment_total_bytes: u64,
        expected_output_type: ExpectedOutputType,
        gemini_verified: bool,
    ) -> Self {
        Self::new_for_provider_with_optional_tag(
            Some(provider.to_string()),
            provider,
            attachment_count,
            attachment_total_bytes,
            expected_output_type,
            gemini_verified,
        )
    }

    fn new_for_provider_with_optional_tag(
        provider_tag: Option<String>,
        capability_provider: Provider,
        attachment_count: usize,
        attachment_total_bytes: u64,
        expected_output_type: ExpectedOutputType,
        gemini_verified: bool,
    ) -> Self {
        let capabilities = match capability_provider {
            Provider::ChatGpt => vec![
                ISOLATED_NEW_TAB_CAPABILITY.to_string(),
                BACKGROUND_ISOLATED_TAB_CAPABILITY.to_string(),
                VERIFIED_FILE_UPLOAD_CAPABILITY.to_string(),
                VERIFIED_MIXED_ATTACHMENT_CAPABILITY.to_string(),
                VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_V2_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_V3_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_V4_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_V5_CAPABILITY.to_string(),
                VERIFIED_MODEL_SELECTION_V6_CAPABILITY.to_string(),
                VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY.to_string(),
                VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY.to_string(),
                VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY.to_string(),
            ],
            Provider::Gemini => {
                let mut caps = vec![
                    ISOLATED_NEW_TAB_CAPABILITY.to_string(),
                    BACKGROUND_ISOLATED_TAB_CAPABILITY.to_string(),
                    VERIFIED_FILE_UPLOAD_CAPABILITY.to_string(),
                    VERIFIED_MIXED_ATTACHMENT_CAPABILITY.to_string(),
                    VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY.to_string(),
                    VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY.to_string(),
                ];
                if gemini_verified {
                    caps.push(VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY.to_string());
                    caps.push(VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY.to_string());
                }
                caps
            }
            Provider::Claude => vec![
                ISOLATED_NEW_TAB_CAPABILITY.to_string(),
                BACKGROUND_ISOLATED_TAB_CAPABILITY.to_string(),
                VERIFIED_FILE_UPLOAD_CAPABILITY.to_string(),
                VERIFIED_MIXED_ATTACHMENT_CAPABILITY.to_string(),
                VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY.to_string(),
                VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY.to_string(),
            ],
        };
        Self {
            schema_version: SESSION_RECEIPT_SCHEMA_VERSION,
            provider: provider_tag,
            capability: ISOLATED_NEW_TAB_CAPABILITY.to_string(),
            capabilities,
            attachment_verification: AttachmentVerification::Pending,
            attachment_count,
            attachment_total_bytes,
            prompt_submission: PromptSubmission::NotStarted,
            failure_code: None,
            model_selection: ModelSelection::NotRequested,
            model_selection_contract: None,
            model_selection_evidence: None,
            model_selection_direct_semantic_count: None,
            model_selection_position_count: None,
            failure_stage: None,
            expected_output_type,
            response_completion: ResponseCompletion::Pending,
            downloaded_image_count: 0,
            response_failure_code: None,
            image_download_source: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionReceiptEvent {
    AttachmentsVerified,
    AttachmentsFailed,
    PromptIntentRecorded,
    PromptSubmitted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptSubmissionFailureDisposition {
    SafeBeforeClick,
    UnknownAfterClick,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PromptSubmissionFailure {
    disposition: PromptSubmissionFailureDisposition,
    message: String,
    response_failure_code: Option<ResponseFailureCode>,
}

impl PromptSubmissionFailure {
    fn safe(message: impl Into<String>) -> Self {
        Self {
            disposition: PromptSubmissionFailureDisposition::SafeBeforeClick,
            message: message.into(),
            response_failure_code: None,
        }
    }

    fn unknown(message: impl Into<String>) -> Self {
        Self {
            disposition: PromptSubmissionFailureDisposition::UnknownAfterClick,
            message: message.into(),
            response_failure_code: None,
        }
    }

    fn provider_rejected(message: impl Into<String>) -> Self {
        Self {
            disposition: PromptSubmissionFailureDisposition::UnknownAfterClick,
            message: message.into(),
            response_failure_code: Some(ResponseFailureCode::ProviderRejected),
        }
    }

    fn with_context(mut self, context: &str) -> Self {
        self.message = format!("{}: {}", context, self.message);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AttachmentSummary {
    file_names: Vec<String>,
    total_bytes: u64,
}

impl AttachmentSummary {
    fn count(&self) -> usize {
        self.file_names.len()
    }
}

struct ChromeInstanceLock {
    file: std::fs::File,
}

impl Drop for ChromeInstanceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn open_private_flock_file(path: &Path) -> Result<std::fs::File, String> {
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err("chrome-instance.flock 路徑不是可信任的 regular file".to_string());
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("無法開啟 {}：{}", path.display(), error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("無法設定 chrome-instance.flock 權限：{}", error))?;
    }
    Ok(file)
}

fn acquire_chrome_instance_shared_lock() -> Result<ChromeInstanceLock, String> {
    let path = chrome_instance_lock_path()?;
    acquire_chrome_instance_shared_lock_at(&path)
}

fn acquire_chrome_instance_shared_lock_at(path: &Path) -> Result<ChromeInstanceLock, String> {
    let file = open_private_flock_file(path)?;
    file.lock_shared()
        .map_err(|error| format!("無法取得 chrome-instance 共享鎖：{}", error))?;
    Ok(ChromeInstanceLock { file })
}

fn try_acquire_chrome_instance_exclusive_lock() -> Result<Option<ChromeInstanceLock>, String> {
    let path = chrome_instance_lock_path()?;
    try_acquire_chrome_instance_exclusive_lock_at(&path)
}

fn try_acquire_chrome_instance_exclusive_lock_at(
    path: &Path,
) -> Result<Option<ChromeInstanceLock>, String> {
    let file = open_private_flock_file(path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(ChromeInstanceLock { file })),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(_) => Ok(None),
    }
}

struct ProviderLease {
    file: std::fs::File,
    _path: PathBuf,
}

impl Drop for ProviderLease {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_provider_lease(provider: Provider, session_id: &str) -> Result<ProviderLease, String> {
    let path = provider_lease_path(provider)?;
    acquire_provider_lease_at(&path, provider, session_id)
}

fn acquire_provider_lease_at(
    path: &Path,
    provider: Provider,
    session_id: &str,
) -> Result<ProviderLease, String> {
    if let Some(parent) = path.parent() {
        ensure_private_directory(parent)?;
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err("ask-bridge lease 路徑不是受信任的 regular file".to_string());
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("無法開啟 {}：{}", path.display(), error))?;
    file.try_lock_exclusive().map_err(|_| {
        format!(
            "{} 目前已有另一個 ask-bridge 工作；請等待該工作完成後再試",
            provider.display_name()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("無法設定 ask-bridge lease 權限：{}", error))?;
    }

    let record = serde_json::json!({
        "pid": std::process::id(),
        "provider": provider.to_string(),
        "session_id": validate_session_id(session_id)?,
    });
    let content = serde_json::to_vec(&record)
        .map_err(|error| format!("無法序列化 ask-bridge lease：{}", error))?;
    file.set_len(0)
        .map_err(|error| format!("無法清理 ask-bridge lease：{}", error))?;
    (&file)
        .write_all(&content)
        .map_err(|error| format!("無法寫入 ask-bridge lease：{}", error))?;
    file.sync_all()
        .map_err(|error| format!("無法同步 ask-bridge lease：{}", error))?;

    Ok(ProviderLease {
        file,
        _path: path.to_path_buf(),
    })
}

fn ensure_private_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("受保護狀態目錄不是可信任的 directory".to_string());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)
                .map_err(|error| format!("無法建立受保護狀態目錄：{}", error))?;
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|error| format!("無法驗證受保護狀態目錄：{}", error))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("受保護狀態目錄建立後不是可信任的 directory".to_string());
            }
        }
        Err(error) => return Err(format!("無法檢查受保護狀態目錄：{}", error)),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("無法設定受保護狀態目錄權限：{}", error))?;
    }
    Ok(())
}

pub(crate) fn write_private_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("無法判定 receipt 目錄：{}", path.display()))?;
    ensure_private_directory(parent)?;
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err("受保護 JSON 目標不是可信任的 regular file".to_string());
    }

    let temp_path = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    ));
    let content = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("無法序列化 session receipt：{}", error))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options
            .open(&temp_path)
            .map_err(|error| format!("無法建立暫存 receipt：{}", error))?;
        file.write_all(&content)
            .map_err(|error| format!("無法寫入 session receipt：{}", error))?;
        file.sync_all()
            .map_err(|error| format!("無法同步 session receipt：{}", error))?;
        std::fs::rename(&temp_path, path)
            .map_err(|error| format!("無法原子發布 session receipt：{}", error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("無法設定 session receipt 權限：{}", error))?;
            let parent_directory = std::fs::File::open(parent)
                .map_err(|error| format!("無法開啟 receipt 目錄以同步：{}", error))?;
            parent_directory
                .sync_all()
                .map_err(|error| format!("無法同步 receipt 目錄：{}", error))?;
        }
        Ok::<(), String>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn read_session_receipt(path: &Path) -> Result<SessionReceipt, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("無法讀取 session receipt metadata：{}", error))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("session receipt 不是可信任的 regular file".to_string());
    }
    let receipt: SessionReceipt = serde_json::from_slice(
        &std::fs::read(path).map_err(|error| format!("無法讀取 session receipt：{}", error))?,
    )
    .map_err(|error| format!("session receipt 格式無效：{}", error))?;
    if receipt.schema_version != SESSION_RECEIPT_SCHEMA_VERSION {
        return Err("session receipt schema version 不相容".to_string());
    }
    Ok(receipt)
}

pub(crate) fn write_attachment_probe_receipt(
    path: &Path,
    probe: &AttachmentProbeSummary,
) -> Result<(), String> {
    let receipt = read_session_receipt(path)?;
    // attachment_probe is an additive field; prompt_submission stays
    // not_started for the verify-attachments-only mode.
    let mut json =
        serde_json::to_value(&receipt).map_err(|error| format!("無法序列化 receipt：{}", error))?;
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "attachment_probe".to_string(),
            serde_json::to_value(probe).unwrap_or_default(),
        );
    }
    write_private_json(path, &json)?;
    Ok(())
}

fn write_session_receipt_preserving_attachment_probe(
    path: &Path,
    receipt: &SessionReceipt,
) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("無法讀取 session receipt metadata：{}", error))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("session receipt 不是可信任的 regular file".to_string());
    }
    let existing = serde_json::from_slice::<Value>(
        &std::fs::read(path).map_err(|error| format!("無法讀取 session receipt：{}", error))?,
    )
    .map_err(|error| format!("session receipt 格式無效：{}", error))?;
    let attachment_probe = existing.get("attachment_probe").cloned();
    let mut updated = serde_json::to_value(receipt)
        .map_err(|error| format!("無法序列化 session receipt：{}", error))?;
    if let (Some(probe), Some(object)) = (attachment_probe, updated.as_object_mut()) {
        object.insert("attachment_probe".to_string(), probe);
    }
    write_private_json(path, &updated)
}

pub(crate) fn record_model_selection_verified(
    path: &Path,
    outcome: ModelSelectionOutcome,
) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    if receipt.prompt_submission != PromptSubmission::NotStarted {
        return Err("prompt 已開始後不得回寫模型選擇 verified".to_string());
    }
    if receipt.model_selection == ModelSelection::Failed {
        return Err("模型選擇已失敗後不得回寫 verified".to_string());
    }
    receipt.model_selection = ModelSelection::Verified;
    receipt.model_selection_contract = Some(outcome.contract);
    receipt.model_selection_evidence = Some(outcome.evidence);
    match outcome.contract {
        ModelSelectionContract::ReasoningOrderedControlV3 => {
            let count = outcome.direct_semantic_count.filter(|count| *count <= 3);
            if count.is_none() {
                return Err("v5 verified receipt 缺少合法的 direct semantic count".to_string());
            }
            receipt.model_selection_direct_semantic_count = count;
            receipt.model_selection_position_count = None;
        }
        ModelSelectionContract::ReasoningLabeledOrderedControlV4 => {
            let position_count = outcome
                .position_count
                .filter(|count| (2..=8).contains(count));
            let count = outcome.direct_semantic_count;
            let counts_are_legal = match (position_count, count) {
                (Some(span), Some(count)) => count >= 1 && count <= span,
                _ => false,
            };
            if !counts_are_legal {
                return Err("v6 verified receipt 缺少合法的 labeled position count".to_string());
            }
            receipt.model_selection_position_count = position_count;
            receipt.model_selection_direct_semantic_count = count;
        }
        ModelSelectionContract::LegacyMenuV1
        | ModelSelectionContract::ReasoningSliderV1
        | ModelSelectionContract::ReasoningCalibratedControlV2
        | ModelSelectionContract::GeminiModeMenuV1 => {
            receipt.model_selection_direct_semantic_count = None;
            receipt.model_selection_position_count = None;
        }
    }
    receipt.failure_stage = None;
    receipt.failure_code = None;
    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("模型選擇 verified receipt 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

pub(crate) fn record_model_selection_failed_for_provider(
    path: &Path,
    provider: Provider,
) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    if receipt.prompt_submission != PromptSubmission::NotStarted {
        return Err("prompt 已開始後不得標記模型選擇安全失敗".to_string());
    }
    receipt.model_selection = ModelSelection::Failed;
    receipt.model_selection_contract = None;
    receipt.model_selection_evidence = None;
    receipt.model_selection_direct_semantic_count = None;
    receipt.model_selection_position_count = None;
    receipt.failure_stage = Some(MODEL_SELECTION_FAILURE_STAGE.to_string());
    receipt.failure_code = Some(
        match provider {
            Provider::Gemini => GEMINI_MODEL_SELECTION_FAILURE_CODE,
            Provider::ChatGpt | Provider::Claude => MODEL_SELECTION_FAILURE_CODE,
        }
        .to_string(),
    );
    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("模型選擇 failed receipt 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

#[cfg(test)]
fn record_model_selection_failed(path: &Path) -> Result<(), String> {
    record_model_selection_failed_for_provider(path, Provider::ChatGpt)
}

pub(crate) fn record_auth_failed(path: &Path, failure_code: &str) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    if receipt.prompt_submission != PromptSubmission::NotStarted {
        return Err("prompt 已開始後不得標記 auth 失敗".to_string());
    }
    receipt.failure_stage = Some(AUTH_FAILURE_STAGE.to_string());
    receipt.failure_code = Some(failure_code.to_string());
    receipt.attachment_verification = AttachmentVerification::Pending;
    receipt.prompt_submission = PromptSubmission::NotStarted;
    receipt.response_completion = ResponseCompletion::Pending;
    receipt.downloaded_image_count = 0;
    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("auth failed receipt 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

pub(crate) fn record_session_receipt_event(
    path: &Path,
    event: SessionReceiptEvent,
) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    match event {
        SessionReceiptEvent::AttachmentsVerified => {
            if receipt.attachment_verification != AttachmentVerification::Pending
                || receipt.prompt_submission != PromptSubmission::NotStarted
            {
                return Err("附件驗證狀態轉移不合法".to_string());
            }
            receipt.attachment_verification = AttachmentVerification::Verified;
            receipt.failure_code = None;
        }
        SessionReceiptEvent::AttachmentsFailed => {
            if receipt.attachment_verification != AttachmentVerification::Pending
                || receipt.prompt_submission != PromptSubmission::NotStarted
            {
                return Err("prompt intent 後不得標記附件為安全失敗".to_string());
            }
            receipt.attachment_verification = AttachmentVerification::Failed;
            receipt.failure_code = Some(ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string());
        }
        SessionReceiptEvent::PromptIntentRecorded => {
            if receipt.attachment_verification != AttachmentVerification::Verified
                || receipt.prompt_submission != PromptSubmission::NotStarted
            {
                return Err("附件尚未驗證或 prompt 已開始，拒絕記錄新的 submit intent".to_string());
            }
            receipt.prompt_submission = PromptSubmission::IntentRecorded;
        }
        SessionReceiptEvent::PromptSubmitted => {
            if receipt.prompt_submission != PromptSubmission::IntentRecorded {
                return Err("沒有 durable intent，拒絕標記 prompt submitted".to_string());
            }
            receipt.prompt_submission = PromptSubmission::Submitted;
        }
    }
    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("session receipt 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

pub(crate) fn record_prompt_submission_failure(
    path: &Path,
    disposition: PromptSubmissionFailureDisposition,
    response_failure_code: Option<ResponseFailureCode>,
) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    if receipt.attachment_verification != AttachmentVerification::Verified
        || receipt.prompt_submission != PromptSubmission::IntentRecorded
    {
        return Err("prompt submission failure receipt 狀態不合法".to_string());
    }
    if receipt.response_completion != ResponseCompletion::Pending {
        return Err("prompt submission failure 不得覆寫既有 response 終態".to_string());
    }

    receipt.failure_stage = Some(PROMPT_SUBMISSION_FAILURE_STAGE.to_string());
    match disposition {
        PromptSubmissionFailureDisposition::SafeBeforeClick => {
            receipt.failure_code = Some(PROMPT_SUBMISSION_PRECLICK_FAILURE_CODE.to_string());
            receipt.response_failure_code = None;
        }
        PromptSubmissionFailureDisposition::UnknownAfterClick => {
            receipt.failure_code = Some(PROMPT_SUBMISSION_UNKNOWN_FAILURE_CODE.to_string());
            receipt.response_completion = ResponseCompletion::Unknown;
            receipt.response_failure_code = Some(
                response_failure_code.unwrap_or(ResponseFailureCode::PromptSubmissionStateUnknown),
            );
        }
    }

    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("prompt submission failure receipt 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

pub(crate) fn record_session_response_outcome(
    path: &Path,
    completion: ResponseCompletion,
    downloaded_image_count: usize,
    failure_code: Option<ResponseFailureCode>,
) -> Result<(), String> {
    record_session_response_outcome_with_image_source(
        path,
        completion,
        downloaded_image_count,
        failure_code,
        None,
    )
}

pub(crate) fn record_session_response_outcome_with_image_source(
    path: &Path,
    completion: ResponseCompletion,
    downloaded_image_count: usize,
    failure_code: Option<ResponseFailureCode>,
    image_download_source: Option<ImageDownloadSource>,
) -> Result<(), String> {
    let mut receipt = read_session_receipt(path)?;
    if receipt.prompt_submission == PromptSubmission::NotStarted {
        return Err("prompt 尚未開始，不得記錄 response terminal outcome".to_string());
    }
    if completion == ResponseCompletion::Pending {
        return Err("response outcome 不得回寫 pending".to_string());
    }
    if receipt.response_completion == ResponseCompletion::Unknown
        && completion != ResponseCompletion::Unknown
    {
        return Err("unknown response outcome 不得改寫為其他終態".to_string());
    }
    if receipt.response_completion == ResponseCompletion::Completed
        && completion != ResponseCompletion::Completed
    {
        return Err("completed response outcome 不得倒退".to_string());
    }
    if downloaded_image_count < receipt.downloaded_image_count {
        return Err("下載圖片計數不得倒退".to_string());
    }
    if completion == ResponseCompletion::Unknown && failure_code.is_none() {
        return Err("unknown response outcome 必須包含固定 failure code".to_string());
    }

    receipt.response_completion = completion;
    receipt.downloaded_image_count = downloaded_image_count;
    receipt.response_failure_code = failure_code;
    receipt.image_download_source = if completion == ResponseCompletion::Completed
        && failure_code.is_none()
        && downloaded_image_count > 0
        && receipt.expected_output_type == ExpectedOutputType::Image
        && receipt.provider.as_deref() == Some("gemini")
    {
        image_download_source
    } else {
        None
    };
    write_session_receipt_preserving_attachment_probe(path, &receipt)?;
    let persisted = read_session_receipt(path)?;
    if persisted != receipt {
        return Err("response outcome 原子更新後驗證失敗".to_string());
    }
    Ok(())
}

fn write_session_receipt(
    provider: Provider,
    session_id: &str,
    attachment_count: usize,
    attachment_total_bytes: u64,
    expected_output_type: ExpectedOutputType,
) -> Result<PathBuf, String> {
    let session_id = validate_session_id(session_id)?;
    let path = session_receipt_path(&session_id)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(
                "session receipt 已存在；請使用新的 UUID，避免重用舊分頁 ownership".to_string(),
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("無法檢查 session receipt：{}", error)),
    }
    let receipt = SessionReceipt::new_for_provider(
        provider,
        attachment_count,
        attachment_total_bytes,
        expected_output_type,
    );
    write_private_json(&path, &receipt)?;
    let persisted = read_session_receipt(&path)?;
    if persisted != receipt {
        return Err("session receipt 驗證失敗：內容與本次工作不一致".to_string());
    }
    SESSION_RECEIPT_CREATED.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(path)
}

pub(crate) fn capabilities_value() -> Value {
    capabilities_value_with_gemini_verified(GEMINI_LIVE_PHASE0B_VERIFIED)
}

pub(crate) fn capabilities_value_with_gemini_verified(gemini_verified: bool) -> Value {
    let mut advertised = vec![
        ISOLATED_NEW_TAB_CAPABILITY,
        BACKGROUND_ISOLATED_TAB_CAPABILITY,
        BACKGROUND_LAUNCH_ISOLATION_CAPABILITY,
        BACKGROUND_LOGIN_LAUNCH_CAPABILITY,
        VERIFIED_FILE_UPLOAD_CAPABILITY,
        VERIFIED_MIXED_ATTACHMENT_CAPABILITY,
        VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY,
        VERIFIED_MODEL_SELECTION_CAPABILITY,
        VERIFIED_MODEL_SELECTION_V2_CAPABILITY,
        VERIFIED_MODEL_SELECTION_V3_CAPABILITY,
        VERIFIED_MODEL_SELECTION_V4_CAPABILITY,
        VERIFIED_MODEL_SELECTION_V5_CAPABILITY,
        VERIFIED_MODEL_SELECTION_V6_CAPABILITY,
        VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY,
        VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY,
        VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY,
    ];
    if gemini_verified {
        advertised.push(VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY);
        advertised.push(VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY);
    }
    advertised.push(STRUCTURED_FAILURE_DIAGNOSTICS_CAPABILITY);
    let mut root = serde_json::json!({
        "schema_version": 2,
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": advertised,
        "isolated_new_tab_v1": {
            "flag": "--new-tab-preserve-existing",
            "session_id_flag": "--session-id",
            "receipt": "0600-json",
            "ownership": "exact-page-id",
            "lease": "provider-scoped-cross-process"
        },
        "background_isolated_tab_v1": {
            "new_page_background": "headless",
            "new_page_background_flag": "--background-tab",
            "foreground": "visible",
            "scope": "isolated-new-tab-only"
        },
        "background_launch_isolation_v1": {
            "launch_activation": "suppressed",
            "launch_visibility": "hidden",
            "mechanism": "macos-launchservices-open-gj",
            "applies_when": "headless=true",
            "scope": "cold-start-only",
            "fallback": "bounded-poll-and-hide-ask-bridge-chrome-pids"
        },
        "background_login_launch_v1": {
            "launch_activation": "suppressed",
            "launch_visibility": "visible",
            "tab_creation": "background",
            "bring_to_front": false,
            "reuse_reveal": "unhide-without-activation",
            "mechanism": "macos-launchservices-open-g-no-startup-window",
            "applies_when": "command=login",
            "scope": "login-only"
        },
        "verified_file_upload_v1": {
            "verification": "filename-multiset-stable-dom-probe",
            "stable_probes": ATTACHMENT_REQUIRED_STABLE_PROBES,
            "probe_interval_ms": ATTACHMENT_VERIFY_POLL_INTERVAL.as_millis(),
            "timeout_seconds": ATTACHMENT_VERIFY_TIMEOUT.as_secs(),
            "timeout_per_file_seconds": 15,
            "submit_before_verified": false
        },
        "verified_mixed_attachment_upload_v1": {
            "verification": "typed-document-image-stable-dom-probe",
            "document_evidence": "filename-multiset",
            "image_evidence": "preview-delta-natural-dimensions",
            "upload_sequence": "documents-first-then-images",
            "stable_probes": ATTACHMENT_REQUIRED_STABLE_PROBES,
            "probe_interval_ms": ATTACHMENT_VERIFY_POLL_INTERVAL.as_millis(),
            "timeout_seconds": ATTACHMENT_VERIFY_TIMEOUT.as_secs(),
            "timeout_per_file_seconds": 15,
            "submit_before_verified": false,
            "receipt_fields": ["attachment_probe"]
        },
        "verified_prompt_submission_outcome_v1": {
            "failure_stage": PROMPT_SUBMISSION_FAILURE_STAGE,
            "safe_before_click_code": PROMPT_SUBMISSION_PRECLICK_FAILURE_CODE,
            "unknown_after_click_code": PROMPT_SUBMISSION_UNKNOWN_FAILURE_CODE,
            "unknown_response_code": "prompt_submission_state_unknown",
            "echo_verification": "semantic_projection_v2",
            "prompt_or_response_text_in_receipt": false
        },
        "verified_image_response_completion_v1": {
            "expected_output_flag": "--image-output",
            "verification": "new-assistant-no-generation-control-loaded-large-image-stable-dom",
            "user_delta": 1,
            "assistant_delta": 1,
            "minimum_image_dimension": GENERATED_IMAGE_MIN_DIMENSION,
            "stable_probes": RESPONSE_REQUIRED_STABLE_PROBES,
            "probe_interval_ms": RESPONSE_POLL_INTERVAL.as_millis(),
            "zero_images_exit_success": false,
            "download_error_exit_success": false,
            "interference_result": "unknown",
            "receipt_fields": [
                "expected_output_type",
                "response_completion",
                "downloaded_image_count",
                "response_failure_code"
            ]
        },
        "verified_logical_turn_image_v1": {
            "applies_when": "expected_output_type=image",
            "counting_unit": "logical-turn",
            "turn_scope_attributes": [
                "data-turn-key",
                "data-content-search-turn-key",
                "data-turn-id"
            ],
            "message_node_policy": "group-siblings-of-one-turn-before-counting",
            "image_scan_scope": "every-message-node-of-the-latest-logical-turn",
            "user_delta": 1,
            "assistant_delta": 1,
            "distinct_turn_delta_policy": "fail-closed",
            "receipt_fields": [
                "expected_output_type",
                "response_completion",
                "downloaded_image_count",
                "response_failure_code"
            ]
        },
        "verified_text_response_backend_v1": {
            "applies_when": "expected_output_type=text",
            "completion_source": "chatgpt-backend-conversation-api",
            "conversation_endpoint": "/backend-api/conversation/<conversation-id>",
            "session_endpoint": "/api/auth/session",
            "identity_gate": "linear-chain-user-delta-exactly-one-and-single-end-turn-answer-after-newest-prompt",
            "assistant_node_policy": "count-only-end-turn-final-answers",
            "finish_state": "finished_successfully",
            "probe_interval_ms": (RESPONSE_POLL_INTERVAL.as_millis() as usize)
                * BACKEND_RESPONSE_POLL_TICKS,
            "fetch_timeout_ms": BACKEND_RESPONSE_FETCH_TIMEOUT_MS,
            "dom_fallback": "kept-as-primary-signal-for-images-and-non-chatgpt",
            "receipt_fields": [
                "expected_output_type",
                "response_completion",
                "response_failure_code"
            ]
        },
        "verified_model_selection_v1": {
            "selection_contracts": ["legacy_menu_v1", "reasoning_slider_v1"],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "failure_stage",
                "failure_code"
            ]
        },
        "verified_model_selection_v2": {
            "selection_contracts": ["legacy_menu_v1", "reasoning_slider_v1"],
            "evidence": ["checked_state_v1", "accessible_label_v1", "bounded_ordinal_v1"],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "trusted_input": "mcp_press_key",
            "post_selection_persistence": "close_reopen_state",
            "ordinal_profile": {
                "marker": "data-model-reasoning-effort-slider",
                "role": "slider",
                "min": 0,
                "max": 2,
                "total": 3,
                "mapping": {"instant": 0, "medium": 1, "high": 2},
                "transition": "exact_single_step"
            },
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "model_selection_evidence",
                "failure_stage",
                "failure_code"
            ]
        },
        "verified_model_selection_v3": {
            "selection_contracts": ["legacy_menu_v1", "reasoning_slider_v1"],
            "evidence": ["checked_state_v1", "accessible_label_v1", "bounded_ordinal_v1", "resolved_bounded_ordinal_v2"],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "trusted_input": "mcp_press_key",
            "post_selection_persistence": "close_reopen_state",
            "control_bundle": {
                "marker": "data-model-reasoning-effort-slider",
                "marker_candidates": [
                    "data-model-reasoning-effort-slider",
                    "data-reasoning-slider"
                ],
                "state_owner_relation": ["marker", "descendant"],
                "focus_owner_relation": ["state_owner", "descendant"],
                "role_evidence": ["slider", "native_range", "missing", "conflict"],
                "role_evidence_scope": "state_and_focus_owners"
            },
            "ordinal_profile": {
                "min": 0,
                "max": 2,
                "total": 3,
                "mapping": {"instant": 0, "medium": 1, "high": 2},
                "transition": "exact_single_step"
            },
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "model_selection_evidence",
                "failure_stage",
                "failure_code"
            ]
        },
        "verified_model_selection_v4": {
            "selection_contracts": ["legacy_menu_v1", "reasoning_slider_v1", "reasoning_calibrated_control_v2"],
            "evidence": ["checked_state_v1", "accessible_label_v1", "bounded_ordinal_v1", "resolved_bounded_ordinal_v2", "closed_set_calibration_v1"],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "trusted_input": "mcp_press_key",
            "post_selection_persistence": "close_reopen_state",
            "control_bundle": {
                "marker": "data-model-reasoning-effort-slider",
                "marker_candidates": [
                    "data-model-reasoning-effort-slider",
                    "data-reasoning-slider"
                ],
                "state_owner_relation": ["marker", "descendant"],
                "focus_owner_relation": ["state_owner", "descendant"],
                "role_evidence": ["slider", "native_range", "missing", "conflict"],
                "role_evidence_scope": "state_and_focus_owners"
            },
            "calibration": {
                "closed_set": ["instant", "medium", "high"],
                "minimum_direct_semantics": 2,
                "third_value": "unique_remaining_value",
                "ordinal_is_consistency_check": true
            },
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "model_selection_evidence",
                "failure_stage",
                "failure_code"
            ]
        },
        "verified_model_selection_v5": {
            "selection_contracts": ["legacy_menu_v1", "reasoning_slider_v1", "reasoning_ordered_control_v3"],
            "evidence": ["checked_state_v1", "accessible_label_v1", "bounded_ordinal_v1", "resolved_bounded_ordinal_v2", "ordered_bounded_effort_v1"],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "trusted_input": "mcp_press_key",
            "post_selection_persistence": "close_reopen_state",
            "control_bundle": {
                "marker": "data-model-reasoning-effort-slider",
                "marker_candidates": [
                    "data-model-reasoning-effort-slider",
                    "data-reasoning-slider"
                ],
                "state_owner_relation": ["marker", "descendant"],
                "focus_owner_relation": ["state_owner", "descendant"],
                "role_evidence": ["slider", "native_range", "missing", "conflict"],
                "role_evidence_scope": "state_and_focus_owners"
            },
            "calibration": {
                "domain": "typed_ordered_three_state",
                "closed_set": ["instant", "medium", "high"],
                "rank_mapping": {"instant": 0, "medium": 1, "high": 2},
                "minimum_direct_semantics": 0,
                "maximum_direct_semantics": 3,
                "direct_semantics": "supporting_contradiction_veto_only",
                "target_index_source": "typed_effort_rank",
                "ordinal_is_consistency_check": true
            },
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "model_selection_evidence",
                "model_selection_direct_semantic_count",
                "failure_stage",
                "failure_code"
            ]
        },
        "verified_model_selection_v6": {
            "selection_contracts": [
                "legacy_menu_v1",
                "reasoning_slider_v1",
                "reasoning_labeled_ordered_control_v4"
            ],
            "evidence": [
                "checked_state_v1",
                "accessible_label_v1",
                "bounded_ordinal_v1",
                "resolved_bounded_ordinal_v2",
                "labeled_effort_position_map_v1"
            ],
            "verified_after_selection": true,
            "pre_submit_fail_closed": true,
            "trusted_input": "mcp_press_key",
            "post_selection_persistence": "close_reopen_state",
            "control_bundle": {
                "marker": "data-model-reasoning-effort-slider",
                "marker_candidates": [
                    "data-model-reasoning-effort-slider",
                    "data-reasoning-slider"
                ],
                "state_owner_relation": ["marker", "descendant"],
                "focus_owner_relation": ["state_owner", "descendant"],
                "role_evidence": ["slider", "native_range", "missing", "conflict"],
                "role_evidence_scope": "state_and_focus_owners"
            },
            "labeled_position_map": {
                "domain": "labeled_ordered_position_map",
                "minimum_span": 2,
                "maximum_span": 8,
                "label_source": "nearest_reasoning_container_aria_describedby",
                "target_index_source": "direct_label_match",
                "lock_evidence": [
                    "tick_data_locked",
                    "root_data_locked",
                    "announcement_upgrade_hint"
                ],
                "unknown_label_policy": "skippable_not_selectable",
                "duplicate_label_policy": "fail_closed",
                "minimum_direct_semantics": 1,
                "maximum_direct_semantics": 8,
                "ordinal_is_consistency_check": true
            },
            "receipt_fields": [
                "model_selection",
                "model_selection_contract",
                "model_selection_evidence",
                "model_selection_position_count",
                "model_selection_direct_semantic_count",
                "failure_stage",
                "failure_code"
            ]
        }
    });
    if gemini_verified && let Some(obj) = root.as_object_mut() {
        obj.insert(
            VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY.to_string(),
            serde_json::json!({
                "provider": "gemini",
                "receipt_provider_field": "provider",
                "login_gate": "positive_logged_in_required",
                "upload_mechanism": "two_phase_target_locked_cdp_native",
                "mixed_attachment_upload": VERIFIED_MIXED_ATTACHMENT_CAPABILITY,
                "prompt_submission_outcome": VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY,
                "image_download_contract": "allowlisted_https_or_cdp_cached_zero_untrusted_redirect",
                "text_completion_gate": "verified_output_flush_before_completed",
                "model_selection_contract": "gemini_mode_menu_v1",
                "model_selection_evidence": "gemini_menu_checked_v1",
                "shared_chrome_close_coordination": "chrome_instance_flock_v1"
            }),
        );
        obj.insert(
            VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY.to_string(),
            serde_json::json!({
                "provider": "gemini",
                "mechanism": "cdp_browser_allow_and_name_isolated_temp",
                "button_scope": "verified_turn_unique_generated_image_container",
                "event_correlation": "owned_frame_and_guid",
                "extension_policy": "magic_bytes_sniffing",
                "post_download_reverify": true,
                "fallback_policy": "verified_preview_with_provenance",
                "receipt_fields": ["image_download_source"]
            }),
        );
    }
    root
}

fn print_capabilities(json_output: bool) -> Result<(), String> {
    let value = capabilities_value();
    if json_output {
        println!(
            "{}",
            serde_json::to_string(&value)
                .map_err(|error| format!("無法輸出 capabilities：{}", error))?
        );
    } else {
        println!("ask-bridge capabilities");
        println!("  {}", ISOLATED_NEW_TAB_CAPABILITY);
        println!("  {}", BACKGROUND_ISOLATED_TAB_CAPABILITY);
        println!("  {}", VERIFIED_FILE_UPLOAD_CAPABILITY);
        println!("  {}", VERIFIED_MIXED_ATTACHMENT_CAPABILITY);
        println!("  {}", VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_V2_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_V3_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_V4_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_V5_CAPABILITY);
        println!("  {}", VERIFIED_MODEL_SELECTION_V6_CAPABILITY);
        println!("  {}", VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY);
        println!("  {}", VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY);
        if GEMINI_LIVE_PHASE0B_VERIFIED {
            println!("  {}", VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY);
            println!("  {}", VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY);
        }
        println!("  {}", STRUCTURED_FAILURE_DIAGNOSTICS_CAPABILITY);
        println!("  safe flag: --new-tab-preserve-existing");
    }
    Ok(())
}

fn parse_configured_provider(content: &str) -> Result<Option<Provider>, String> {
    let config: AppConfig =
        serde_json::from_str(content).map_err(|e| format!("Failed to parse config.json: {}", e))?;

    match config.provider {
        Some(provider) => Provider::from_config_value(&provider)
            .map(Some)
            .ok_or_else(|| format!("Invalid provider in config.json: {}", provider)),
        None => Ok(None),
    }
}

fn load_configured_provider() -> Result<Option<Provider>, String> {
    let config_path = config_file_path()?;
    if !config_path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&config_path).map_err(|e| {
        format!(
            "Failed to read config file {}: {}",
            config_path.to_string_lossy(),
            e
        )
    })?;

    parse_configured_provider(&content).map_err(|e| {
        format!(
            "{}. Expected format: {{\"provider\":\"chatgpt\"}} or {{\"provider\":\"gemini\"}}",
            e
        )
    })
}

fn effective_provider(
    cli_provider: Option<Provider>,
    configured_provider: Option<Provider>,
) -> Provider {
    cli_provider
        .or(configured_provider)
        .unwrap_or(Provider::ChatGpt)
}

fn resolve_provider_with<F>(
    cli_provider: Option<Provider>,
    load_provider: F,
) -> Result<Provider, String>
where
    F: FnOnce() -> Result<Option<Provider>, String>,
{
    if let Some(provider) = cli_provider {
        return Ok(provider);
    }

    Ok(effective_provider(None, load_provider()?))
}

fn resolve_provider(cli_provider: Option<Provider>) -> Result<Provider, String> {
    resolve_provider_with(cli_provider, load_configured_provider)
}

fn write_global_provider_config(provider: Provider) -> Result<(), String> {
    let config_path = config_file_path()?;
    write_private_json(
        &config_path,
        &serde_json::json!({"provider": provider.to_string()}),
    )
    .map_err(|error| format!("Failed to write private provider config: {}", error))?;

    println!(
        "Set default provider to '{}' in {}",
        provider,
        config_path.to_string_lossy()
    );

    Ok(())
}

fn run_config_command(cli_provider: Option<Provider>) -> Result<(), String> {
    match cli_provider {
        Some(provider) => write_global_provider_config(provider),
        None => {
            let config_path = config_file_path()?;
            let configured_provider = load_configured_provider()?;
            match configured_provider {
                Some(provider) => {
                    println!("Current default provider: {}", provider);
                }
                None => {
                    println!("No default provider configured.");
                    println!("The effective provider is ChatGPT.");
                }
            }
            if config_path.exists() {
                println!("Config file: {}", config_path.to_string_lossy());
            } else {
                println!(
                    "Config file not created yet: {}",
                    config_path.to_string_lossy()
                );
            }
            println!(
                "Set default provider with: ask-bridge config --provider <chatgpt|gemini|claude>"
            );
            println!("This is a one-time override example: ask-bridge --provider gemini <prompt>");
            Ok(())
        }
    }
}

fn run_update_command() -> Result<(), String> {
    println!("Running ask-bridge update via official installer...");
    println!("Progress: downloading installer and updating binary.");

    #[cfg(target_os = "windows")]
    let status = {
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("Failed to locate current executable path: {}", e))?;
        let update_exe = current_exe
            .parent()
            .ok_or_else(|| "Failed to determine ask-bridge executable directory".to_string())?
            .join("ask-bridge-update.exe");

        if update_exe.exists() {
            let child = Command::new(update_exe)
                .arg(format!("--parent-pid={}", std::process::id()))
                .arg("--wait-seconds=30")
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("Failed to launch ask-bridge-update.exe: {}", e))?;
            println!("Progress: updater started with PID {}.", child.id());
            println!("Progress: update command is running in background.");
            return Ok(());
        }

        println!("ask-bridge-update.exe not found. Falling back to inline installer.");
        Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "irm https://raw.githubusercontent.com/doggy8088/ask-bridge/main/install.ps1 | iex",
            ])
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("Failed to run Windows update command: {}", e))?
    };

    #[cfg(not(target_os = "windows"))]
    let status = Command::new("sh")
        .args([
            "-c",
            "curl -fsSL https://raw.githubusercontent.com/doggy8088/ask-bridge/main/install.sh | bash",
        ])
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("Failed to run macOS/Linux update command: {}", e))?;

    if status.success() {
        println!("Progress: update command completed.");
        Ok(())
    } else {
        Err(format!("Update command failed with exit status {}", status))
    }
}

struct Page {
    id: usize,
    url: String,
    selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedPageBinding {
    session_id: String,
    page_id: usize,
}

/// A safe invocation has exactly one browser page that it may mutate. The
/// binding is process-local and is enforced again before every page-bound MCP
/// call, so a manually selected tab or a second legacy invocation cannot turn
/// a request into a different-tab mutation.
static OWNED_PAGE_BINDING: std::sync::Mutex<Option<OwnedPageBinding>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy, Debug)]
struct PageLoginState {
    id: usize,
    selected: bool,
    login_state: LoginState,
}

fn preferred_provider_page_id(pages: &[PageLoginState]) -> Option<usize> {
    pages
        .iter()
        .find(|page| page.login_state == LoginState::LoggedIn)
        .or_else(|| pages.iter().find(|page| page.selected))
        .or_else(|| pages.first())
        .map(|page| page.id)
}

fn parse_node_version(output: &str) -> Option<(u64, u64, u64)> {
    let version = output.trim().strip_prefix('v').unwrap_or(output.trim());
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;

    if parts.next().is_some() {
        return None;
    }

    Some((major, minor, patch))
}

fn validate_node_version_output(output: &str) -> Result<(), String> {
    let version = parse_node_version(output).ok_or_else(|| {
        format!(
            "Could not parse Node.js version from '{}'. Install a current Node.js LTS release and retry.",
            output.trim()
        )
    })?;
    let (major, minor, patch) = version;
    let supported = (major == 20 && (minor, patch) >= (19, 0))
        || (major == 22 && (minor, patch) >= (12, 0))
        || major >= 23;

    if supported {
        return Ok(());
    }

    Err(format!(
        "Node.js v{major}.{minor}.{patch} is not supported by {MCP_PACKAGE_SPEC}. Supported versions are ^20.19.0, ^22.12.0, or >=23.0.0. Install a current Node.js LTS release, reopen the terminal, and retry."
    ))
}

fn check_node_runtime() -> Result<(), String> {
    let output = Command::new("node")
        .arg("--version")
        .output()
        .map_err(|e| {
            format!(
                "Failed to run 'node --version': {e}. Install Node.js and ensure it is available in PATH."
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "'node --version' exited with status {}. Install a current Node.js LTS release and retry.",
            output.status
        ));
    }

    validate_node_version_output(&String::from_utf8_lossy(&output.stdout))
}

/// Pinned chrome-devtools-mcp package spec. `@latest` would make every npx
/// spawn re-resolve the dist-tag against the npm registry, which was observed
/// stalling; with mcp-cli's timeout-less request wait that hung whole runs
/// (2026-07-11). Bump this version deliberately and re-run the e2e check.
const MCP_PACKAGE_SPEC: &str = "chrome-devtools-mcp@1.5.0";

fn build_chrome_devtools_server_config(quiet_mcp: bool, headless: bool, is_windows: bool) -> Value {
    let mut mcp_args = vec![
        "-y".to_string(),
        MCP_PACKAGE_SPEC.to_string(),
        "--browser-url=http://127.0.0.1:9223".to_string(),
    ];
    if quiet_mcp {
        mcp_args.push("--no-usage-statistics".to_string());
        mcp_args.push("--no-performance-crux".to_string());
    }
    if headless {
        mcp_args.push("--headless".to_string());
    }

    let mut chrome_devtools_server = serde_json::json!({
        "command": if is_windows { "npx.cmd" } else { "npx" },
        "args": mcp_args
    });

    if quiet_mcp {
        chrome_devtools_server["env"] = serde_json::json!({
            "NPM_CONFIG_LOGLEVEL": "error",
            "NPM_CONFIG_PROGRESS": "false",
            "NPM_CONFIG_FUND": "false",
            "NPM_CONFIG_AUDIT": "false",
            "NPM_CONFIG_FUNDING": "0",
            "NPM_CONFIG_UPDATE_NOTIFIER": "false",
            "NO_COLOR": "1",
            "CI": "1",
            "NODE_NO_WARNINGS": "1"
        });
    }

    chrome_devtools_server
}

fn write_mcp_config(quiet_mcp: bool, headless: bool) -> Result<String, String> {
    let config_dir = ask_bridge_state_dir()?;
    let config_path = write_mcp_config_at(
        &config_dir,
        quiet_mcp,
        headless,
        cfg!(target_os = "windows"),
    )?;
    Ok(config_path.to_string_lossy().to_string())
}

fn write_mcp_config_at(
    config_dir: &Path,
    quiet_mcp: bool,
    headless: bool,
    is_windows: bool,
) -> Result<PathBuf, String> {
    ensure_private_directory(config_dir)?;
    let config_path = config_dir.join("mcp_servers.json");

    let chrome_devtools_server =
        build_chrome_devtools_server_config(quiet_mcp, headless, is_windows);

    let config_content = serde_json::json!({
        "mcpServers": {
            "chrome-devtools": chrome_devtools_server
        }
    });

    write_private_json(&config_path, &config_content)
        .map_err(|e| format!("Failed to write private mcp_servers.json: {}", e))?;

    Ok(config_path)
}

fn chrome_profile_path() -> Result<String, String> {
    let mut profile_dir = home::home_dir().ok_or("Could not locate home directory")?;
    profile_dir.push(".config/ask-bridge/chrome-profile");
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("Failed to create chrome profile directory: {}", e))?;

    Ok(profile_dir.to_string_lossy().to_string())
}

fn chrome_pid_path() -> Result<PathBuf, String> {
    let mut path = home::home_dir().ok_or("Could not locate home directory")?;
    path.push(".config/ask-bridge/chrome.pid");
    Ok(path)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct ChromeProcessRecord {
    pid: u32,
    #[serde(default)]
    browser_id: Option<String>,
}

fn parse_chrome_process_record(content: &str) -> Option<ChromeProcessRecord> {
    serde_json::from_str(content).ok().or_else(|| {
        content
            .trim()
            .parse::<u32>()
            .ok()
            .map(|pid| ChromeProcessRecord {
                pid,
                browser_id: None,
            })
    })
}

fn write_chrome_process_record(record: &ChromeProcessRecord) -> Result<(), String> {
    let path = chrome_pid_path()?;
    let content = serde_json::to_string(record)
        .map_err(|e| format!("Failed to serialize Chrome process record: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

fn read_chrome_process_record() -> Option<ChromeProcessRecord> {
    let path = chrome_pid_path().ok()?;
    let content = std::fs::read_to_string(path).ok()?;
    parse_chrome_process_record(&content)
}

fn read_chrome_pid() -> Option<String> {
    read_chrome_process_record().map(|record| record.pid.to_string())
}

fn remove_chrome_pid_file() -> Result<(), String> {
    let path = chrome_pid_path()?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to remove {}: {}", path.display(), e)),
    }
}

fn browser_id_from_websocket_url(url: &str) -> Option<String> {
    const LOOPBACK_PREFIXES: &[&str] = &[
        "ws://127.0.0.1:9223/devtools/browser/",
        "ws://localhost:9223/devtools/browser/",
        "ws://[::1]:9223/devtools/browser/",
    ];
    let id = LOOPBACK_PREFIXES
        .iter()
        .find_map(|prefix| url.strip_prefix(prefix))?
        .trim();
    (!id.is_empty() && !id.contains(['/', '?', '#'])).then(|| id.to_string())
}

fn browser_id_from_version_response(response: &str) -> Option<String> {
    if !http_response_is_complete(response.as_bytes()) {
        return None;
    }
    let (headers, body) = response.split_once("\r\n\r\n")?;
    let status = headers.lines().next()?;
    let mut status_parts = status.split_whitespace();
    if !status_parts.next()?.starts_with("HTTP/") || status_parts.next()? != "200" {
        return None;
    }
    let body = body.trim();
    let version: Value = serde_json::from_str(body).ok()?;
    let websocket_url = version.get("webSocketDebuggerUrl")?.as_str()?;
    browser_id_from_websocket_url(websocket_url)
}

fn http_response_is_complete(response: &[u8]) -> bool {
    let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let body_start = header_end + 4;
    let Ok(headers) = std::str::from_utf8(&response[..header_end]) else {
        return false;
    };
    let content_length = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    });

    content_length
        .and_then(|content_length| body_start.checked_add(content_length))
        .map(|response_length| response.len() >= response_length)
        .unwrap_or(false)
}

fn debug_browser_id() -> Option<String> {
    const MAX_RESPONSE_SIZE: usize = 64 * 1024;
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

    let mut stream = TcpStream::connect("127.0.0.1:9223").ok()?;
    let timeout = Some(Duration::from_millis(500));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    stream
        .write_all(
            b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:9223\r\nConnection: close\r\n\r\n",
        )
        .ok()?;

    let mut response = Vec::new();
    let mut buffer = [0_u8; 4096];
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(bytes_read) => {
                response
                    .len()
                    .checked_add(bytes_read)
                    .filter(|length| *length <= MAX_RESPONSE_SIZE)
                    .map(|_| ())?;
                response.extend_from_slice(&buffer[..bytes_read]);
                if http_response_is_complete(&response) {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => return None,
        }
    }

    if !http_response_is_complete(&response) {
        return None;
    }
    let response = String::from_utf8(response).ok()?;
    browser_id_from_version_response(&response)
}

fn build_chrome_process_record(
    listener_pids: &[String],
    browser_id: Option<&str>,
) -> Option<ChromeProcessRecord> {
    if listener_pids.len() != 1 {
        return None;
    }
    Some(ChromeProcessRecord {
        pid: listener_pids.first()?.parse::<u32>().ok()?,
        browser_id: Some(browser_id?.to_string()),
    })
}

#[cfg(any(target_os = "linux", test))]
const LINUX_CHROME_COMMANDS: &[&str] = &["google-chrome", "google-chrome-stable"];

#[cfg(any(target_os = "linux", test))]
fn first_existing_path(paths: &[&str]) -> Option<String> {
    paths
        .iter()
        .find(|path| Path::new(path).exists())
        .map(|path| (*path).to_string())
}

#[cfg(any(target_os = "linux", test))]
fn find_command_in_path(command: &str, path_env: Option<&std::ffi::OsStr>) -> Option<String> {
    let path_env = path_env?;

    std::env::split_paths(path_env)
        .map(|dir| dir.join(command))
        .find(|path| path.exists())
        .map(|path| path.to_string_lossy().to_string())
}

#[cfg(any(target_os = "linux", test))]
fn find_chrome_command_in_path(path_env: Option<&std::ffi::OsStr>) -> Option<String> {
    LINUX_CHROME_COMMANDS
        .iter()
        .find_map(|command| find_command_in_path(command, path_env))
}

#[cfg(any(target_os = "linux", test))]
fn find_linux_chrome_path(
    path_env: Option<&std::ffi::OsStr>,
    path_candidates: &[&str],
) -> Option<String> {
    find_chrome_command_in_path(path_env).or_else(|| first_existing_path(path_candidates))
}

fn find_chrome_path() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        // 1. Program Files
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", pf);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        } else {
            let path = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
            if std::path::Path::new(path).exists() {
                return Ok(path.to_string());
            }
        }

        // 2. Program Files (x86)
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", pf86);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        } else {
            let path = r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe";
            if std::path::Path::new(path).exists() {
                return Ok(path.to_string());
            }
        }

        // 3. LocalAppData
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", local_app_data);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        }

        Err("Google Chrome was not found in standard Windows installation paths. Please install Google Chrome.".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let path = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        if std::path::Path::new(path).exists() {
            Ok(path.to_string())
        } else {
            Err("Google Chrome not found at /Applications/Google Chrome.app".to_string())
        }
    }

    #[cfg(target_os = "linux")]
    {
        const LINUX_CHROME_PATHS: &[&str] = &[
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/local/bin/google-chrome",
            "/usr/local/bin/google-chrome-stable",
            "/opt/google/chrome/google-chrome",
        ];

        let path_env = std::env::var_os("PATH");
        find_linux_chrome_path(path_env.as_deref(), LINUX_CHROME_PATHS).ok_or_else(|| {
            "Google Chrome was not found in PATH or standard Linux installation paths. Please install Google Chrome or add google-chrome to PATH.".to_string()
        })
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err("Google Chrome auto-detection is not supported on this operating system. Please use macOS, Windows, or Linux.".to_string())
    }
}

/// Resolve the `.app` bundle that contains `chrome_path`.
///
/// macOS LaunchServices (`open -a`) needs the bundle path, not the executable
/// inside `Contents/MacOS`.
fn chrome_app_bundle_path(chrome_path: &str) -> Result<String, String> {
    for ancestor in Path::new(chrome_path).ancestors() {
        if ancestor
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
        {
            return Ok(ancestor.to_string_lossy().to_string());
        }
    }
    Err(format!(
        "Chrome executable '{}' is not inside a .app bundle",
        chrome_path
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct ChromeLaunchPlan {
    program: String,
    args: Vec<String>,
}

/// Build the macOS launch plan for a background Chrome instance.
///
/// A plain `Command::spawn` of the Chrome executable makes macOS activate the
/// new Regular application: the window is ordered to the front and the app
/// becomes frontmost before any asynchronous AppleScript hide can run.  The
/// LaunchServices `open` tool is the supported way to start an application
/// without that activation:
///
/// * `-g` do not bring the application to the foreground
/// * `-j` launch the application hidden (`hidden = true`; headless automation)
/// * `-n` start a new instance even if Chrome is already running
///
/// `hidden = false` keeps the app visible but still non-activating; the
/// interactive login flow uses that mode so its window is ready for the user
/// to switch to without stealing the current foreground focus.
fn background_chrome_launch_plan(
    chrome_path: &str,
    chrome_args: &[String],
    hidden: bool,
) -> Result<ChromeLaunchPlan, String> {
    let bundle_path = chrome_app_bundle_path(chrome_path)?;
    let mut args = vec!["-g".to_string()];
    if hidden {
        args.push("-j".to_string());
    }
    args.extend([
        "-n".to_string(),
        "-a".to_string(),
        bundle_path,
        "--stdout".to_string(),
        "/dev/null".to_string(),
        "--stderr".to_string(),
        "/dev/null".to_string(),
        "--args".to_string(),
    ]);
    args.extend(chrome_args.iter().cloned());
    Ok(ChromeLaunchPlan {
        program: "open".to_string(),
        args,
    })
}

/// How the Chrome instance for the current invocation should be started.
///
/// The three modes exist because "the window is visible to the user" and "the
/// app is allowed to become the foreground app" are orthogonal on macOS: the
/// interactive login flow needs the first without the second, while headless
/// automation needs neither and headful debug commands keep the historical
/// focus-following direct spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChromeStartMode {
    /// Headless automation: hidden app, launched without activation.
    Hidden,
    /// Interactive login: visible app, launched without activation.
    VisibleNonActivating,
    /// Headful debug commands (`dump`, `screenshot`, `get` without
    /// `--headless`): keep the historical direct spawn.
    Direct,
}

impl ChromeStartMode {
    fn hides_instance(self) -> bool {
        matches!(self, ChromeStartMode::Hidden)
    }

    /// True when the launch must be proven not to activate Chrome.
    fn suppresses_activation(self) -> bool {
        matches!(
            self,
            ChromeStartMode::Hidden | ChromeStartMode::VisibleNonActivating
        )
    }
}

fn chrome_start_mode(is_headless: bool, is_login: bool) -> ChromeStartMode {
    if is_login {
        ChromeStartMode::VisibleNonActivating
    } else if is_headless {
        ChromeStartMode::Hidden
    } else {
        ChromeStartMode::Direct
    }
}

/// Default tab foreground contract for this invocation.
///
/// Headless automation and the interactive login flow both create their
/// provider tab in the background; an explicit `--background-tab` (either
/// value) still wins so the two contracts stay decoupled.
fn resolve_background_tab(
    cli_background_tab: Option<bool>,
    is_headless: bool,
    is_login: bool,
) -> bool {
    cli_background_tab.unwrap_or(is_headless || is_login)
}

#[cfg(target_os = "macos")]
fn hide_chrome_process(pid: &str) {
    let script = format!(
        "tell application \"System Events\" to try\nset visible of first application process whose unix id is {} to false\nend try",
        pid
    );
    let _ = Command::new("osascript").arg("-e").arg(&script).status();
}

/// AppleScript that unhides the ask-bridge Chrome process without activating it.
///
/// The process is referenced inline (twice) on purpose: assigning it to an
/// AppleScript variable and then writing `set visible of theVariable to true`
/// silently no-ops on current macOS (osascript still exits 0, verified in
/// T20261004-1930-01), which would leave the login window invisible while the
/// CLI reports a successful reveal.
#[cfg(target_os = "macos")]
fn reveal_chrome_without_activation_script(pid: &str) -> String {
    format!(
        "tell application \"System Events\" to try\nif not (visible of (first application process whose unix id is {pid})) then set visible of (first application process whose unix id is {pid}) to true\nend try",
        pid = pid
    )
}

/// `Some(true)`/`Some(false)` when System Events can read the process's
/// `visible` property, `None` when it cannot (e.g. the process disappeared).
#[cfg(target_os = "macos")]
fn chrome_process_visible(pid: &str) -> Option<bool> {
    let script = format!(
        "tell application \"System Events\" to return visible of (first application process whose unix id is {pid})",
        pid = pid
    );
    let output = Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Best-effort non-activating reveal for the interactive login flow.
///
/// A login can reuse a Chrome instance that an earlier headless automation run
/// started hidden (`open -j`).  System Events can flip the app back to visible
/// without stealing the foreground (verified in T20261004-1930-01); if the
/// AppleScript is blocked the user can still unhide Chrome from the Dock, so a
/// failure only warns instead of failing the login.  The reveal is verified
/// with a bounded poll so a silent no-op is reported instead of claimed as
/// success.
#[cfg(target_os = "macos")]
fn reveal_ask_bridge_chrome_without_activation(profile_path: &str, verbose: bool) {
    let pids = ask_chrome_pids_on_debug_port(profile_path);
    if pids.is_empty() {
        if verbose {
            eprintln!(
                "Warning: Could not locate the ask-bridge Chrome process to reveal; switch to Chrome manually if the login window stays hidden."
            );
        }
        return;
    }
    for pid in &pids {
        let script = reveal_chrome_without_activation_script(pid);
        match Command::new("osascript").arg("-e").arg(&script).status() {
            Ok(status) if status.success() => {
                let mut revealed = false;
                for _ in 0..5 {
                    if chrome_process_visible(pid) == Some(true) {
                        revealed = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                if revealed {
                    if verbose {
                        println!("Revealed ask-bridge Chrome PID {} without activation.", pid);
                    }
                } else {
                    eprintln!(
                        "Warning: ask-bridge Chrome PID {} is still hidden after the non-activating reveal; unhide it from the Dock or with Command-Tab if the login window stays invisible.",
                        pid
                    );
                }
            }
            Ok(status) => eprintln!(
                "Warning: Failed to reveal ask-bridge Chrome without activation (osascript status {}); switch to Chrome manually if the login window stays hidden.",
                status
            ),
            Err(error) => eprintln!(
                "Warning: Failed to run osascript to reveal ask-bridge Chrome: {}; switch to Chrome manually if the login window stays hidden.",
                error
            ),
        }
    }
}

/// Bounded best-effort fallback for Chrome builds that still surface a window
/// despite the hidden LaunchServices start.  The real browser PIDs are
/// discovered on the debug port because `open` exits immediately and reports
/// no child PID.
#[cfg(target_os = "macos")]
fn hide_ask_bridge_chrome_pids(profile_path: &str) {
    let mut pids = Vec::new();
    for _ in 0..30 {
        pids = ask_chrome_pids_on_debug_port(profile_path);
        if !pids.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if pids.is_empty() {
        return;
    }
    for _ in 0..20 {
        for pid in &pids {
            hide_chrome_process(pid);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn start_chrome_if_needed(mode: ChromeStartMode, verbose: bool) -> Result<(), String> {
    let profile_path = chrome_profile_path()?;

    if TcpStream::connect("127.0.0.1:9223").is_ok() {
        let snapshot = inspect_chrome_debug_port(&profile_path);
        if debug_listener_scope_is_unambiguous(&snapshot.listener_pids)
            && chrome_record_matches_current(
                snapshot.record.as_ref(),
                snapshot.browser_id.as_deref(),
                &snapshot.listener_pids,
            )
        {
            if mode.hides_instance() {
                // Force hide any existing background Chrome PIDs asynchronously just in case they are currently visible
                #[cfg(target_os = "macos")]
                {
                    let pids = snapshot.ask_pids.clone();
                    thread::spawn(move || {
                        for pid in &pids {
                            hide_chrome_process(pid);
                        }
                    });
                }
            }
            if verbose && mode.hides_instance() && !is_debug_chrome_background(&profile_path) {
                println!(
                    "Reusing existing ask-bridge Chrome on port 9223. Run `ask-bridge close` if you want to restart it in background mode."
                );
            }
            return Ok(());
        }

        if debug_listener_scope_is_unambiguous(&snapshot.listener_pids)
            && !snapshot.ask_pids.is_empty()
            && build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
                .is_some()
        {
            if let Some(record) =
                build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
            {
                write_chrome_process_record(&record).map_err(|error| {
                    format!("Failed to update Chrome process record: {}", error)
                })?;
            }
            if verbose {
                println!("Reusing the existing ask-bridge Chrome on port 9223.");
            }
            return Ok(());
        }

        return Err(
            "Port 9223 is already used by a non-ask Chrome process. Stop it or use a different debugging port."
                .to_string(),
        );
    }

    if verbose {
        match mode {
            ChromeStartMode::Hidden => println!(
                "Chrome is not running on port 9223. Starting Chrome hidden with remote debugging..."
            ),
            ChromeStartMode::VisibleNonActivating => println!(
                "Chrome is not running on port 9223. Starting Chrome visibly without foreground activation..."
            ),
            ChromeStartMode::Direct => println!(
                "Chrome is not running on port 9223. Starting Chrome with remote debugging..."
            ),
        }
    }

    let chrome_path = find_chrome_path()?;
    let _ = remove_chrome_pid_file();

    let mut chrome_args: Vec<String> = vec![
        "--remote-debugging-port=9223".to_string(),
        format!("--user-data-dir={}", profile_path),
        ASK_BRIDGE_CHROME_MARKER.to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];

    if mode.hides_instance() {
        chrome_args.push("--ask-bridge-background".to_string());
        chrome_args.push("--disable-blink-features=AutomationControlled".to_string());
        chrome_args.push("--window-size=1440,1200".to_string());
        chrome_args.push("--window-position=-2000,-2000".to_string());
    }

    // macOS: starting without an initial browser window is what keeps the
    // freshly launched Chrome from activating itself.  Chrome creates the
    // startup window (and activates) even under `open -g`; the provider tab is
    // created afterwards through CDP with `background: true`.  This applies to
    // both the hidden headless start and the visible non-activating login
    // start; only the latter keeps the instance itself un-hidden.
    #[cfg(target_os = "macos")]
    if mode.suppresses_activation() {
        chrome_args.push("--no-startup-window".to_string());
    }

    #[cfg(target_os = "macos")]
    let launched_through_launchservices = mode.suppresses_activation();
    #[cfg(not(target_os = "macos"))]
    let launched_through_launchservices = false;

    let launcher_pid = if launched_through_launchservices {
        // On macOS a plain spawn activates the new Chrome app and steals focus
        // before any fallback AppleScript hide can run.  LaunchServices
        // `open -g [-j] -n` starts the instance without foreground activation:
        // `-j` (hidden) for headless automation, without `-j` (visible but
        // still non-activating) for the interactive login flow.  A
        // LaunchServices failure is reported instead of silently falling back
        // to the focus-stealing direct spawn.
        let plan =
            background_chrome_launch_plan(&chrome_path, &chrome_args, mode.hides_instance())?;
        let status = Command::new(&plan.program)
            .args(&plan.args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| format!("Failed to launch Chrome via LaunchServices: {}", error))?;
        if !status.success() {
            return Err(format!(
                "LaunchServices refused to start Chrome without foreground activation (open status {})",
                status
            ));
        }
        None
    } else {
        let mut cmd = Command::new(&chrome_path);
        cmd.args(&chrome_args);
        #[cfg(target_os = "windows")]
        {
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        let child = cmd
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to start Google Chrome: {}", e))?;
        Some(child.id())
    };

    if verbose {
        match launcher_pid {
            Some(pid) => println!(
                "Started ask-bridge Chrome PID {} with profile {}.",
                pid, profile_path
            ),
            None => println!(
                "{} with profile {}.",
                match mode {
                    ChromeStartMode::VisibleNonActivating =>
                        "Requested a visible, non-activating Chrome launch via LaunchServices",
                    _ => "Requested hidden background Chrome via LaunchServices",
                },
                profile_path
            ),
        }
    }

    if mode.hides_instance() {
        #[cfg(target_os = "macos")]
        {
            // Fallback only: `open -g -j` already starts the instance hidden,
            // but keep hiding the real browser PIDs in case a Chrome build
            // still surfaces a window.  `open` exits immediately, so the
            // launcher PID is useless here; the debug-port owner PIDs are
            // discovered instead.
            let profile_for_hide = profile_path.clone();
            thread::spawn(move || {
                hide_ask_bridge_chrome_pids(&profile_for_hide);
            });
        }
    }

    // Wait for Chrome to listen and prove that the listener belongs to this launch.
    let startup_deadline = Instant::now() + Duration::from_secs(15);
    let mut last_identity_error = None;
    while Instant::now() < startup_deadline {
        if TcpStream::connect("127.0.0.1:9223").is_ok() {
            let snapshot = inspect_chrome_debug_port(&profile_path);
            if let Some(record) =
                build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
            {
                if let Err(error) = write_chrome_process_record(&record) {
                    return Err(format!(
                        "Failed to record Chrome process identity: {}",
                        error
                    ));
                }
                if verbose {
                    match launcher_pid {
                        Some(pid) if pid != record.pid => println!(
                            "Recorded actual Chrome listener PID {} (launcher PID {}).",
                            record.pid, pid
                        ),
                        Some(_) => {}
                        None => println!("Recorded Chrome listener PID {}.", record.pid),
                    }
                }
                if verbose {
                    println!("Chrome started and listening on port 9223.");
                }
                return Ok(());
            }
            last_identity_error = Some(
                "Chrome did not expose a valid CDP browser identity on port 9223.".to_string(),
            );
        }
        thread::sleep(Duration::from_millis(100));
    }

    let _ = remove_chrome_pid_file();
    match last_identity_error {
        Some(error) => Err(format!(
            "Failed to identify active Chrome listener: {}",
            error
        )),
        None => Err("Timed out waiting for Chrome to start on port 9223".to_string()),
    }
}

fn normalize_profile_match_text(value: &str) -> String {
    let normalized = value.replace('\\', "/").replace(['"', '\''], "");

    #[cfg(target_os = "windows")]
    {
        normalized.to_ascii_lowercase()
    }

    #[cfg(not(target_os = "windows"))]
    {
        normalized
    }
}

fn command_has_argument(command: &str, argument: &str) -> bool {
    command.match_indices(argument).any(|(start, matched)| {
        let before_is_boundary = start == 0
            || command[..start]
                .chars()
                .next_back()
                .map(char::is_whitespace)
                .unwrap_or(false);
        let end = start + matched.len();
        let after_is_boundary = end == command.len()
            || command[end..]
                .chars()
                .next()
                .map(char::is_whitespace)
                .unwrap_or(false);
        before_is_boundary && after_is_boundary
    })
}

fn command_uses_profile(command: &str, profile_path: &str) -> bool {
    let command = normalize_profile_match_text(command);
    let profile_path = normalize_profile_match_text(profile_path);

    command_has_argument(&command, &format!("--user-data-dir={}", profile_path))
        || command_has_argument(&command, &format!("--user-data-dir {}", profile_path))
}

fn command_identifies_ask_chrome(command: &str, profile_path: &str) -> bool {
    command_uses_profile(command, profile_path)
        || command_has_argument(command, ASK_BRIDGE_CHROME_MARKER)
}

fn find_ask_chrome_owner_pid_with<C, P>(
    listener_pid: &str,
    profile_path: &str,
    mut command_for: C,
    mut parent_for: P,
) -> Option<String>
where
    C: FnMut(&str) -> Option<String>,
    P: FnMut(&str) -> Option<String>,
{
    let mut current_pid = listener_pid.to_string();

    for _ in 0..16 {
        if command_for(&current_pid)
            .map(|command| command_identifies_ask_chrome(&command, profile_path))
            .unwrap_or(false)
        {
            return Some(current_pid);
        }

        let parent_pid = parent_for(&current_pid)?;
        if parent_pid.is_empty() || parent_pid == "0" || parent_pid == current_pid {
            return None;
        }
        current_pid = parent_pid;
    }

    None
}

fn chrome_record_matches_browser(record: &ChromeProcessRecord, browser_id: Option<&str>) -> bool {
    matches!(
        (record.browser_id.as_deref(), browser_id),
        (Some(recorded_id), Some(current_id)) if recorded_id == current_id
    )
}

fn chrome_record_matches_current(
    record: Option<&ChromeProcessRecord>,
    browser_id: Option<&str>,
    listener_pids: &[String],
) -> bool {
    record.is_some_and(|record| chrome_record_matches_browser(record, browser_id))
        && listener_pids.len() == 1
}

fn find_ask_chrome_owner_pids_with<C, P>(
    listener_pids: &[String],
    profile_path: &str,
    mut command_for: C,
    mut parent_for: P,
) -> Vec<String>
where
    C: FnMut(&str) -> Option<String>,
    P: FnMut(&str) -> Option<String>,
{
    let mut ask_pids = Vec::new();
    for listener_pid in listener_pids {
        let ask_pid = find_ask_chrome_owner_pid_with(
            listener_pid,
            profile_path,
            &mut command_for,
            &mut parent_for,
        );

        if let Some(ask_pid) = ask_pid
            && !ask_pids.contains(&ask_pid)
        {
            ask_pids.push(ask_pid);
        }
    }
    ask_pids
}

struct ChromeDebugSnapshot {
    listener_pids: Vec<String>,
    record: Option<ChromeProcessRecord>,
    browser_id: Option<String>,
    ask_pids: Vec<String>,
}

fn debug_listener_scope_is_unambiguous(listener_pids: &[String]) -> bool {
    listener_pids.len() <= 1
}

fn inspect_chrome_debug_port(profile_path: &str) -> ChromeDebugSnapshot {
    let listener_pids = debug_port_listener_pids();
    let record = read_chrome_process_record();
    let browser_id = debug_browser_id();
    let ask_pids = find_ask_chrome_owner_pids_with(
        &listener_pids,
        profile_path,
        process_command,
        process_parent_pid,
    );
    ChromeDebugSnapshot {
        listener_pids,
        record,
        browser_id,
        ask_pids,
    }
}

fn ask_chrome_pids_on_debug_port(profile_path: &str) -> Vec<String> {
    inspect_chrome_debug_port(profile_path).ask_pids
}

#[cfg(target_os = "windows")]
fn parse_windows_netstat_listener_pids(output: &str, port: u16) -> Vec<String> {
    let mut pids = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5
            || !fields[0].eq_ignore_ascii_case("TCP")
            || !fields[3].eq_ignore_ascii_case("LISTENING")
            || fields[1]
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse::<u16>().ok())
                != Some(port)
        {
            continue;
        }

        let pid = fields[4];
        if pid.chars().all(|character| character.is_ascii_digit())
            && !pids.iter().any(|existing| existing == pid)
        {
            pids.push(pid.to_string());
        }
    }
    pids
}

fn debug_port_listener_pids() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("netstat").args(["-ano", "-p", "tcp"]).output();

        match output {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                parse_windows_netstat_listener_pids(&stdout, 9223)
            }
            _ => Vec::new(),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("lsof")
            .args(["-tiTCP:9223", "-sTCP:LISTEN"])
            .output();

        match output {
            Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(target_os = "windows")]
fn parse_wmic_column_value(output: &str) -> Option<String> {
    let mut non_empty_lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    non_empty_lines.next()?;
    non_empty_lines.next().map(str::to_string)
}

fn process_command(pid: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("wmic")
            .args([
                "process",
                "where",
                &format!("processid={}", pid),
                "get",
                "commandline",
            ])
            .output();

        if let Ok(out) = output
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(command) = parse_wmic_column_value(&stdout) {
                return Some(command);
            }
        }

        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-CimInstance Win32_Process -Filter 'ProcessId = {}').CommandLine",
                    pid
                ),
            ])
            .output();

        if let Ok(out) = output
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !stdout.is_empty() {
                return Some(stdout);
            }
        }

        None
    }

    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("ps")
            .args(["-p", pid, "-o", "command="])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn process_parent_pid(pid: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("wmic")
            .args([
                "process",
                "where",
                &format!("processid={}", pid),
                "get",
                "parentprocessid",
            ])
            .output();

        if let Ok(out) = output
            && out.status.success()
            && let Some(parent_pid) = parse_wmic_column_value(&String::from_utf8_lossy(&out.stdout))
        {
            return Some(parent_pid);
        }

        let output = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-CimInstance Win32_Process -Filter 'ProcessId = {}').ParentProcessId",
                    pid
                ),
            ])
            .output();

        if let Ok(out) = output
            && out.status.success()
        {
            let parent_pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !parent_pid.is_empty() {
                return Some(parent_pid);
            }
        }

        None
    }

    #[cfg(not(target_os = "windows"))]
    {
        let output = Command::new("ps")
            .args(["-p", pid, "-o", "ppid="])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let parent_pid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if parent_pid.is_empty() {
            None
        } else {
            Some(parent_pid)
        }
    }
}

fn is_debug_chrome_background(profile_path: &str) -> bool {
    ask_chrome_pids_on_debug_port(profile_path)
        .iter()
        .any(|pid| {
            process_command(pid)
                .map(|cmd| cmd.contains("--ask-bridge-background"))
                .unwrap_or(false)
        })
}

fn close_ask_chrome_on_debug_port(profile_path: &str) -> Result<bool, String> {
    let snapshot = inspect_chrome_debug_port(profile_path);
    if snapshot.listener_pids.is_empty() {
        if TcpStream::connect("127.0.0.1:9223").is_ok() {
            return Err(
                "Port 9223 is active, but ask-bridge could not identify its listener process. No process was closed."
                    .to_string(),
            );
        }
        if let Err(_error) = remove_chrome_pid_file() {
            // ignore cleanup failure when port is already closed
        }
        return Ok(false);
    }
    if !debug_listener_scope_is_unambiguous(&snapshot.listener_pids) {
        return Err(
            "Multiple processes are listening on port 9223, so ask-bridge cannot safely determine which process to close. No process was closed."
                .to_string(),
        );
    }

    if snapshot.ask_pids.is_empty() {
        return Err(
            "Port 9223 is already used by a non-ask Chrome process. Stop it or use a different debugging port."
                .to_string(),
        );
    }

    for pid in &snapshot.ask_pids {
        #[cfg(target_os = "windows")]
        {
            let _ = Command::new("taskkill").args(["/PID", pid, "/T"]).status();
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = Command::new("kill").args(["-TERM", pid]).status();
        }
    }

    for _ in 0..50 {
        if TcpStream::connect("127.0.0.1:9223").is_err() {
            let _ = remove_chrome_pid_file();
            return Ok(true);
        }
        thread::sleep(Duration::from_millis(100));
    }

    Err("Timed out waiting for existing ask-bridge Chrome to stop".to_string())
}

static FORWARD_MCP_STDERR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// One MCP session per run: a single long-lived chrome-devtools-mcp child plus
/// the tokio runtime that drives its background reader tasks.
///
/// Upstream called `McpClient::call_tool` per browser action, which spawns a
/// fresh `npx chrome-devtools-mcp` child for every single action (~50 per
/// query) and waits on its response without any timeout — one stalled npx
/// spawn hung the whole run forever (2026-07-11). Reusing one connection
/// removes the re-spawn churn; `MCP_CALL_TIMEOUT` turns any remaining stall
/// into a loud, bounded error (see `mcp_error_is_transport` for why the failed
/// call is not replayed).
struct McpSession {
    connection: McpConnection,
    runtime: tokio::runtime::Runtime,
    config_path: String,
}

static MCP_SESSION: std::sync::Mutex<Option<McpSession>> = std::sync::Mutex::new(None);

const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(90);
const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
struct McpOperationDeadline {
    expires_at: Instant,
}

impl McpOperationDeadline {
    fn from_timeout(timeout: Duration) -> Result<Self, String> {
        Self::from_start(Instant::now(), timeout)
    }

    fn from_start(started_at: Instant, timeout: Duration) -> Result<Self, String> {
        let expires_at = started_at
            .checked_add(timeout)
            .ok_or_else(|| "MCP operation deadline overflow".to_string())?;
        Ok(Self { expires_at })
    }

    fn phase_timeout(self, cap: Duration, phase: &str) -> Result<Duration, String> {
        self.phase_timeout_at(Instant::now(), cap, phase)
    }

    fn phase_timeout_at(
        self,
        now: Instant,
        cap: Duration,
        phase: &str,
    ) -> Result<Duration, String> {
        let remaining = self.expires_at.saturating_duration_since(now);
        if remaining.is_zero() {
            return Err(format!("MCP operation deadline exhausted before {}", phase));
        }
        Ok(remaining.min(cap))
    }
}

fn mcp_session_connect(
    config_path: &str,
    deadline: Option<McpOperationDeadline>,
) -> Result<McpSession, String> {
    if let Some(deadline) = deadline {
        deadline.phase_timeout(MCP_CONNECT_TIMEOUT, "MCP config load")?;
    }
    let client = McpClient::load(Some(config_path))
        .map_err(|e| format!("Failed to load MCP config: {}", e))?;
    let server_config = client
        .server_config("chrome-devtools")
        .map_err(|e| format!("Missing chrome-devtools MCP server config: {}", e))?;
    // A multi-thread runtime with one worker keeps the connection's background
    // stdout/stderr reader tasks running between calls (a current-thread
    // runtime only makes progress inside block_on).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to create async runtime for MCP session: {}", e))?;
    let connection = runtime.block_on(async {
        // Connect the stdio transport directly: mcp-cli's default path first
        // tries its persistent daemon, which re-execs this binary with
        // `--daemon` — an entrypoint ask-bridge does not implement — so that
        // path can only ever fail and fall back.
        let connect_future = async {
            match &server_config {
                ServerConfig::Stdio(stdio_config) => {
                    StdioClient::connect("chrome-devtools", stdio_config)
                        .await
                        .map(McpConnection::Stdio)
                }
                _ => client.connect("chrome-devtools").await,
            }
        };
        let connect_timeout = match deadline {
            Some(deadline) => deadline.phase_timeout(MCP_CONNECT_TIMEOUT, "MCP session connect")?,
            None => MCP_CONNECT_TIMEOUT,
        };
        match tokio::time::timeout(connect_timeout, connect_future).await {
            Err(_) => Err(format!(
                "Failed to start chrome-devtools MCP server: timed out after {}s",
                connect_timeout.as_secs()
            )),
            Ok(result) => {
                result.map_err(|e| format!("Failed to start chrome-devtools MCP server: {}", e))
            }
        }
    })?;
    Ok(McpSession {
        connection,
        runtime,
        config_path: config_path.to_string(),
    })
}

fn mcp_session_reset(
    slot: &mut Option<McpSession>,
    deadline: Option<McpOperationDeadline>,
) -> Result<(), String> {
    if let Some(session) = slot.take() {
        let McpSession {
            connection,
            runtime,
            ..
        } = session;
        // Best-effort close (kills the child); if even that stalls, dropping
        // the runtime stops the background tasks and the orphaned child exits
        // on stdin EOF.
        let close_timeout = match deadline {
            Some(deadline) => {
                match deadline.phase_timeout(MCP_CLOSE_TIMEOUT, "MCP session reset") {
                    Ok(timeout) => timeout,
                    Err(error) => {
                        drop(connection);
                        drop(runtime);
                        return Err(error);
                    }
                }
            }
            None => MCP_CLOSE_TIMEOUT,
        };
        let _ = runtime
            .block_on(async { tokio::time::timeout(close_timeout, connection.close()).await });
    }
    Ok(())
}

fn mcp_session_call(
    slot: &mut Option<McpSession>,
    config_path: &str,
    tool: &str,
    args: Value,
    call_timeout: Duration,
    deadline: Option<McpOperationDeadline>,
) -> Result<Value, String> {
    let needs_connect = slot
        .as_ref()
        .map(|session| session.config_path != config_path)
        .unwrap_or(true);
    if needs_connect {
        mcp_session_reset(slot, deadline)?;
        *slot = Some(mcp_session_connect(config_path, deadline)?);
    }
    let session = slot.as_ref().expect("session connected above");
    let tool_timeout = match deadline {
        Some(deadline) => deadline.phase_timeout(call_timeout, "MCP tool call")?,
        None => call_timeout,
    };
    session.runtime.block_on(async {
        match tokio::time::timeout(tool_timeout, session.connection.call_tool(tool, args)).await {
            Err(_) => Err(format!(
                "MCP tool '{}' timed out after {}s",
                tool,
                tool_timeout.as_secs()
            )),
            Ok(result) => result.map_err(|e| format!("mcp-cli library call failed: {}", e)),
        }
    })
}

/// Errors that mean the MCP transport itself is dead or wedged: our own
/// timeouts, or transport-level failures (dead child / closed pipes — exact
/// phrases from mcp-cli's StdioClient). These earn a session reset so the next
/// command starts clean. The failed call is deliberately NOT replayed: a
/// timed-out request may already have executed in the browser (replaying a
/// submit would double-post), and a fresh chrome-devtools-mcp child forgets
/// the selected page (a replay could act on the wrong tab). Application-level
/// tool errors (e.g. a JS exception from evaluate_script) propagate unchanged.
fn mcp_error_is_transport(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("timed out")
        || lower.contains("deadline exhausted")
        || lower.contains("failed to send request to process stdin")
        || lower.contains("server process exited unexpectedly")
        || lower.contains("stdio response receiver canceled")
        || lower.contains("failed to start chrome-devtools mcp server")
}

fn call_mcp_tool_raw(config_path: &str, tool: &str, args: Value) -> Result<Value, String> {
    call_mcp_tool_raw_with_deadline(config_path, tool, args, None)
}

fn call_mcp_tool_raw_with_deadline(
    config_path: &str,
    tool: &str,
    args: Value,
    deadline: Option<McpOperationDeadline>,
) -> Result<Value, String> {
    let _stderr_guard = if FORWARD_MCP_STDERR.load(std::sync::atomic::Ordering::Relaxed) {
        None
    } else {
        Some(
            gag::Gag::stderr()
                .map_err(|e| format!("Failed to suppress MCP stderr in quiet mode: {}", e))?,
        )
    };

    let mut slot = MCP_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match mcp_session_call(
        &mut slot,
        config_path,
        tool,
        args,
        MCP_CALL_TIMEOUT,
        deadline,
    ) {
        Ok(value) => Ok(value),
        Err(error) => {
            if mcp_error_is_transport(&error) {
                let _ = mcp_session_reset(&mut slot, deadline);
                return Err(format!(
                    "{} (MCP session was reset; re-run the command)",
                    error
                ));
            }
            Err(error)
        }
    }
}

fn bind_owned_page(session_id: &str, page_id: usize) -> Result<(), String> {
    let session_id = validate_session_id(session_id)?;
    let mut binding = OWNED_PAGE_BINDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if binding.is_some() {
        return Err("本程序已有 active owned page；不得覆寫分頁 ownership".to_string());
    }
    *binding = Some(OwnedPageBinding {
        session_id,
        page_id,
    });
    Ok(())
}

fn clear_owned_page() {
    let mut binding = OWNED_PAGE_BINDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *binding = None;
}

fn owned_page_binding() -> Option<OwnedPageBinding> {
    OWNED_PAGE_BINDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn page_bound_mcp_tool(tool: &str) -> bool {
    !matches!(
        tool,
        "list_pages" | "new_page" | "select_page" | "close_page"
    )
}

fn call_mcp_tool(config_path: &str, tool: &str, args: Value) -> Result<Value, String> {
    call_mcp_tool_with_deadline(config_path, tool, args, None)
}

fn call_mcp_tool_with_deadline(
    config_path: &str,
    tool: &str,
    args: Value,
    deadline: Option<McpOperationDeadline>,
) -> Result<Value, String> {
    if let Some(binding) = owned_page_binding() {
        if tool == "close_page" || tool == "new_page" {
            return Err(format!(
                "isolated session {} 不允許 {}，以免破壞既有或未受管頁籤",
                binding.session_id, tool
            ));
        }
        if tool == "select_page" {
            let requested_page_id = args.get("pageId").and_then(Value::as_u64);
            if requested_page_id != Some(binding.page_id as u64) {
                return Err(format!(
                    "isolated session {} 只能選取 owned page ID {}",
                    binding.session_id, binding.page_id
                ));
            }
        }
        if page_bound_mcp_tool(tool) {
            call_mcp_tool_raw_with_deadline(
                config_path,
                "select_page",
                serde_json::json!({
                    "pageId": binding.page_id,
                    "bringToFront": false
                }),
                deadline,
            )?;
        }
    }
    call_mcp_tool_raw_with_deadline(config_path, tool, args, deadline)
}

/// Decide whether to close the owned tab after a verified success.
///
/// Returns the exact owned page ID to close, or an `Err` with a reason to
/// skip. This is a pure decision: it never performs any MCP call, so it can be
/// tested without a live browser. Cleanup is refused for submitted/unknown
/// outcomes, identity-changed responses, unknown downloads, and unbounded
/// pages.
fn decide_owned_tab_cleanup(
    binding: Option<&OwnedPageBinding>,
    receipt: Option<&SessionReceipt>,
) -> Result<usize, String> {
    let Some(binding) = binding else {
        return Err("no active owned page binding; nothing to clean up".to_string());
    };
    let Some(receipt) = receipt else {
        return Err("no session receipt; cannot verify success outcome".to_string());
    };
    if receipt.response_completion != ResponseCompletion::Completed {
        return Err(format!(
            "response outcome is not Completed ({:?}); skipping cleanup",
            receipt.response_completion
        ));
    }
    if receipt.response_failure_code.is_some() {
        return Err("response failure recorded; skipping cleanup".to_string());
    }
    if receipt.expected_output_type == ExpectedOutputType::Image
        && receipt.downloaded_image_count == 0
    {
        return Err("image download count is unknown/empty; skipping cleanup".to_string());
    }
    Ok(binding.page_id)
}

/// Verify the exact owned page still exists in the live page list before
/// closing it, so cleanup can never close an existing or unowned tab (e.g. a
/// newly-created page that reused the ID after the owned page disappeared).
fn verify_owned_page_present(
    page_id: usize,
    current_page_ids: &std::collections::HashSet<usize>,
) -> Result<(), String> {
    if current_page_ids.contains(&page_id) {
        Ok(())
    } else {
        Err(format!(
            "owned page ID {} is no longer present; skipping cleanup",
            page_id
        ))
    }
}

/// Internal cleanup: after a verified success, raw-close the exact owned page.
///
/// This is a SUPPORTING, non-gating step. It deliberately uses
/// `call_mcp_tool_raw` so it does NOT relax the general isolated mutation
/// guard in `call_mcp_tool` (which still rejects `close_page`/`new_page`).
/// Any failure is surfaced as an `Err` for the caller to sanitise into a
/// warning; it never changes the success receipt, downloaded images, output
/// files, or process exit success.
fn cleanup_owned_page_after_success(
    config_path: &str,
    receipt_path: Option<&Path>,
) -> Result<(), String> {
    let binding = owned_page_binding();
    let receipt = match receipt_path {
        Some(path) => Some(read_session_receipt(path)?),
        None => None,
    };
    let page_id = decide_owned_tab_cleanup(binding.as_ref(), receipt.as_ref())?;
    let current_page_ids: std::collections::HashSet<usize> = list_pages(config_path)?
        .into_iter()
        .map(|page| page.id)
        .collect();
    verify_owned_page_present(page_id, &current_page_ids)?;
    call_mcp_tool_raw(
        config_path,
        "close_page",
        serde_json::json!({ "pageId": page_id }),
    )?;
    clear_owned_page();
    Ok(())
}

/// Run owned-tab cleanup after a verified success, sanitising any failure to a
/// warning string. Returns `None` on success (or when there is nothing to
/// clean up) and `Some(warning)` on failure, so the caller can print the
/// warning without changing the already-verified success result.
fn run_owned_tab_cleanup_warning(config_path: &str, receipt_path: Option<&Path>) -> Option<String> {
    match cleanup_owned_page_after_success(config_path, receipt_path) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "Warning: could not close owned tab after success: {}",
            error
        )),
    }
}

fn parse_pages(text: &str) -> Vec<Page> {
    let mut pages = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("##") {
            continue;
        }
        if let Some((id_str, rest)) = line.split_once(':') {
            let id = match id_str.trim().parse::<usize>() {
                Ok(id) => id,
                Err(_) => continue,
            };
            let rest = rest.trim();
            let (url, selected) = if rest.ends_with("[selected]") {
                let url = rest.strip_suffix("[selected]").unwrap().trim().to_string();
                (url, true)
            } else {
                (rest.to_string(), false)
            };
            pages.push(Page { id, url, selected });
        }
    }
    pages
}

fn parse_script_result(val: &Value) -> Result<Value, String> {
    let text = val
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| "Could not extract text field from evaluate_script result".to_string())?;

    let start_tag = "```json";

    if let Some(start_pos) = text.find(start_tag) {
        let json_start = start_pos + start_tag.len();
        let json_str = text[json_start..].trim_start();
        let mut values = serde_json::Deserializer::from_str(json_str).into_iter::<Value>();
        let parsed = values
            .next()
            .ok_or_else(|| "JSON parsing error: missing JSON value".to_string())?
            .map_err(|e| format!("JSON parsing error: {}", e))?;
        let remainder = json_str[values.byte_offset()..].trim_start();
        let after_fence = remainder
            .strip_prefix("```")
            .ok_or_else(|| "Could not find closing JSON fence in script result".to_string())?;
        if !matches!(after_fence.chars().next(), None | Some('\r') | Some('\n')) {
            return Err("Invalid closing JSON fence in script result".to_string());
        }
        return Ok(parsed);
    }

    Err("Could not find JSON fencing in script result".to_string())
}

fn tool_text(val: &Value) -> Result<String, String> {
    val.get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .map(|text| text.to_string())
        .ok_or_else(|| "Could not extract text field from tool result".to_string())
}

fn take_snapshot_text(config_path: &str) -> Result<String, String> {
    let res = call_mcp_tool(config_path, "take_snapshot", serde_json::json!({}))?;
    tool_text(&res)
}

fn extract_snapshot_uid(line: &str) -> Option<String> {
    let marker_pos = line.find("uid=")?;
    let mut rest = line[marker_pos + 4..].trim_start();
    rest = rest.trim_start_matches(['"', '\'', '[']);
    let uid: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ']')
        .collect();
    if uid.is_empty() { None } else { Some(uid) }
}

fn find_snapshot_uid(snapshot: &str, include: &[&str], exclude: &[&str]) -> Option<String> {
    snapshot.lines().find_map(|line| {
        let lower = line.to_lowercase();
        let includes_all = include
            .iter()
            .all(|needle| lower.contains(&needle.to_lowercase()));
        let excludes_all = exclude
            .iter()
            .all(|needle| !lower.contains(&needle.to_lowercase()));
        if includes_all && excludes_all {
            extract_snapshot_uid(line)
        } else {
            None
        }
    })
}

fn is_glow_available() -> bool {
    Command::new("glow")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn render_markdown(markdown: &str, use_glow: bool) -> Result<(), String> {
    if markdown.is_empty() {
        return Ok(());
    }

    if use_glow {
        let glow = Command::new("glow")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn();

        if let Ok(mut child) = glow {
            let stdin_opt = child.stdin.take();
            if let Some(mut stdin) = stdin_opt {
                let _ = stdin.write_all(markdown.as_bytes()).map_err(|e| {
                    eprintln!("Failed to send Markdown content to glow: {}", e);
                });
            }

            match child.wait() {
                Ok(status) if status.success() => {
                    return Ok(());
                }
                Ok(status) => {
                    eprintln!("glow exited with status: {}", status);
                }
                Err(e) => {
                    eprintln!("Failed to wait for glow process: {}", e);
                }
            }
        }
    }

    print!("{}", markdown);
    io::stdout()
        .flush()
        .map_err(|e| format!("Failed to flush stdout: {}", e))?;

    Ok(())
}

fn validate_provider_feature_support(_provider: Provider, _cli: &Cli) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn declares_verified_upload_and_isolated_capabilities() {
        let capabilities = capabilities_value();
        let advertised = capabilities["capabilities"]
            .as_array()
            .expect("capabilities array")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(advertised.contains(&ISOLATED_NEW_TAB_CAPABILITY));
        assert!(advertised.contains(&BACKGROUND_ISOLATED_TAB_CAPABILITY));
        assert!(advertised.contains(&BACKGROUND_LAUNCH_ISOLATION_CAPABILITY));
        assert!(advertised.contains(&BACKGROUND_LOGIN_LAUNCH_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_FILE_UPLOAD_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_MIXED_ATTACHMENT_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_IMAGE_RESPONSE_COMPLETION_CAPABILITY));
        assert!(advertised.contains(&STRUCTURED_FAILURE_DIAGNOSTICS_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_MODEL_SELECTION_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_MODEL_SELECTION_V2_CAPABILITY));
        assert!(advertised.contains(&VERIFIED_MODEL_SELECTION_V3_CAPABILITY));
        assert_eq!(
            capabilities["isolated_new_tab_v1"]["flag"].as_str(),
            Some("--new-tab-preserve-existing")
        );
        assert_eq!(
            capabilities["background_isolated_tab_v1"]["new_page_background"].as_str(),
            Some("headless")
        );
        assert_eq!(
            capabilities["background_isolated_tab_v1"]["foreground"].as_str(),
            Some("visible")
        );
        assert_eq!(
            capabilities["background_isolated_tab_v1"]["scope"].as_str(),
            Some("isolated-new-tab-only")
        );
        assert_eq!(
            capabilities["background_isolated_tab_v1"]["new_page_background_flag"].as_str(),
            Some("--background-tab")
        );
        assert_eq!(
            capabilities["background_launch_isolation_v1"]["launch_activation"].as_str(),
            Some("suppressed")
        );
        assert_eq!(
            capabilities["background_launch_isolation_v1"]["launch_visibility"].as_str(),
            Some("hidden")
        );
        assert_eq!(
            capabilities["background_launch_isolation_v1"]["scope"].as_str(),
            Some("cold-start-only")
        );
        assert_eq!(
            capabilities["background_login_launch_v1"]["launch_activation"].as_str(),
            Some("suppressed")
        );
        assert_eq!(
            capabilities["background_login_launch_v1"]["launch_visibility"].as_str(),
            Some("visible")
        );
        assert_eq!(
            capabilities["background_login_launch_v1"]["tab_creation"].as_str(),
            Some("background")
        );
        assert_eq!(
            capabilities["background_login_launch_v1"]["bring_to_front"].as_bool(),
            Some(false)
        );
        assert_eq!(
            capabilities["background_login_launch_v1"]["reuse_reveal"].as_str(),
            Some("unhide-without-activation")
        );
        assert_eq!(
            capabilities["verified_file_upload_v1"]["verification"].as_str(),
            Some("filename-multiset-stable-dom-probe")
        );
        assert_eq!(
            capabilities["verified_mixed_attachment_upload_v1"]["verification"].as_str(),
            Some("typed-document-image-stable-dom-probe")
        );
        assert_eq!(
            capabilities["verified_image_response_completion_v1"]["verification"].as_str(),
            Some("new-assistant-no-generation-control-loaded-large-image-stable-dom")
        );
        assert_eq!(
            capabilities["verified_image_response_completion_v1"]["zero_images_exit_success"]
                .as_bool(),
            Some(false)
        );
        assert_eq!(
            capabilities["verified_image_response_completion_v1"]["user_delta"].as_u64(),
            Some(1)
        );
        assert_eq!(
            capabilities["verified_model_selection_v1"]["pre_submit_fail_closed"].as_bool(),
            Some(true)
        );
        assert_eq!(
            capabilities["verified_model_selection_v1"]["selection_contracts"],
            serde_json::json!(["legacy_menu_v1", "reasoning_slider_v1"])
        );
        assert_eq!(
            capabilities["verified_model_selection_v2"]["evidence"],
            serde_json::json!([
                "checked_state_v1",
                "accessible_label_v1",
                "bounded_ordinal_v1"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v2"]["ordinal_profile"]["mapping"],
            serde_json::json!({"instant": 0, "medium": 1, "high": 2})
        );
        assert_eq!(
            capabilities["verified_model_selection_v3"]["evidence"],
            serde_json::json!([
                "checked_state_v1",
                "accessible_label_v1",
                "bounded_ordinal_v1",
                "resolved_bounded_ordinal_v2"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v3"]["control_bundle"]["role_evidence"],
            serde_json::json!(["slider", "native_range", "missing", "conflict"])
        );
        for capability in [
            "verified_model_selection_v3",
            "verified_model_selection_v4",
            "verified_model_selection_v5",
            "verified_model_selection_v6",
        ] {
            assert_eq!(
                capabilities[capability]["control_bundle"]["marker_candidates"],
                serde_json::json!([
                    "data-model-reasoning-effort-slider",
                    "data-reasoning-slider"
                ])
            );
            assert_eq!(
                capabilities[capability]["control_bundle"]["role_evidence_scope"],
                serde_json::json!("state_and_focus_owners")
            );
        }
        assert_eq!(
            capabilities["verified_model_selection_v4"]["evidence"],
            serde_json::json!([
                "checked_state_v1",
                "accessible_label_v1",
                "bounded_ordinal_v1",
                "resolved_bounded_ordinal_v2",
                "closed_set_calibration_v1"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v4"]["selection_contracts"],
            serde_json::json!([
                "legacy_menu_v1",
                "reasoning_slider_v1",
                "reasoning_calibrated_control_v2"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v4"]["calibration"]["minimum_direct_semantics"],
            serde_json::json!(2)
        );
        assert_eq!(
            capabilities["verified_model_selection_v5"]["evidence"],
            serde_json::json!([
                "checked_state_v1",
                "accessible_label_v1",
                "bounded_ordinal_v1",
                "resolved_bounded_ordinal_v2",
                "ordered_bounded_effort_v1"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v5"]["selection_contracts"],
            serde_json::json!([
                "legacy_menu_v1",
                "reasoning_slider_v1",
                "reasoning_ordered_control_v3"
            ])
        );
        assert_eq!(
            capabilities["verified_model_selection_v5"]["calibration"]["rank_mapping"],
            serde_json::json!({"instant": 0, "medium": 1, "high": 2})
        );
        assert_eq!(
            capabilities["verified_model_selection_v5"]["calibration"]["minimum_direct_semantics"],
            serde_json::json!(0)
        );
        assert_eq!(
            capabilities["verified_model_selection_v5"]["calibration"]["maximum_direct_semantics"],
            serde_json::json!(3)
        );
        assert!(
            capabilities["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "verified_model_selection_v5")
        );
        assert!(
            capabilities["version"]
                .as_str()
                .unwrap()
                .contains("preserve")
        );

        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--new-tab-preserve-existing",
            "--session-id",
            "00000000-0000-4000-8000-000000000001",
            "prompt",
        ])
        .unwrap();
        assert!(cli.new_tab_preserve_existing);
        assert_eq!(
            cli.session_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert!(
            Cli::try_parse_from([
                "ask-bridge",
                "--session-id",
                "00000000-0000-4000-8000-000000000001",
                "prompt"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "ask-bridge",
                "--new",
                "--new-tab-preserve-existing",
                "--session-id",
                "00000000-0000-4000-8000-000000000001",
                "prompt",
            ])
            .is_err()
        );
        let probe = Cli::try_parse_from(["ask-bridge", "session-probe", "--json"]).unwrap();
        assert!(matches!(
            probe.command,
            Some(Commands::SessionProbe { json: true })
        ));
    }

    #[test]
    fn isolated_new_page_args_maps_background_tab_to_cdp_background() {
        let background = isolated_new_page_args("https://chatgpt.com/", true);
        assert_eq!(background["url"].as_str(), Some("https://chatgpt.com/"));
        assert_eq!(background["background"].as_bool(), Some(true));

        let foreground = isolated_new_page_args("https://chatgpt.com/", false);
        assert_eq!(foreground["url"].as_str(), Some("https://chatgpt.com/"));
        assert_eq!(foreground["background"].as_bool(), Some(false));
    }

    #[test]
    fn background_tab_flag_decouples_tab_activation_from_headless() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--background-tab=false",
            "--new-tab-preserve-existing",
            "--session-id",
            "00000000-0000-4000-8000-000000000001",
            "prompt",
        ])
        .unwrap();
        assert_eq!(cli.background_tab, Some(false));
        assert!(cli.headless, "visible Chrome is requested separately");

        let defaulted = Cli::try_parse_from([
            "ask-bridge",
            "--new-tab-preserve-existing",
            "--session-id",
            "00000000-0000-4000-8000-000000000001",
            "prompt",
        ])
        .unwrap();
        assert_eq!(defaulted.background_tab, None);

        let shorthand = Cli::try_parse_from([
            "ask-bridge",
            "--background-tab",
            "--new-tab-preserve-existing",
            "--session-id",
            "00000000-0000-4000-8000-000000000001",
            "prompt",
        ])
        .unwrap();
        assert_eq!(shorthand.background_tab, Some(true));
    }

    #[test]
    fn background_chrome_launch_plan_uses_hidden_launchservices_start() {
        let chrome_args = vec![
            "--remote-debugging-port=9223".to_string(),
            "--ask-bridge-background".to_string(),
        ];
        let plan = background_chrome_launch_plan(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            &chrome_args,
            true,
        )
        .expect("launch plan");
        assert_eq!(plan.program, "open");
        assert_eq!(
            &plan.args[..8],
            &[
                "-g",
                "-j",
                "-n",
                "-a",
                "/Applications/Google Chrome.app",
                "--stdout",
                "/dev/null",
                "--stderr",
            ]
        );
        assert_eq!(
            &plan.args[8..11],
            &["/dev/null", "--args", "--remote-debugging-port=9223"]
        );
        assert_eq!(plan.args[11], "--ask-bridge-background");
    }

    #[test]
    fn login_launch_plan_is_visible_but_never_activating() {
        let chrome_args = vec![
            "--remote-debugging-port=9223".to_string(),
            "--no-startup-window".to_string(),
        ];
        let plan = background_chrome_launch_plan(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            &chrome_args,
            false,
        )
        .expect("launch plan");
        assert_eq!(plan.program, "open");
        assert_eq!(
            &plan.args[..7],
            &[
                "-g",
                "-n",
                "-a",
                "/Applications/Google Chrome.app",
                "--stdout",
                "/dev/null",
                "--stderr",
            ]
        );
        assert!(
            !plan.args.iter().any(|argument| argument == "-j"),
            "the login launch must stay visible: {:?}",
            plan.args
        );
        assert_eq!(plan.args[8], "--args");
        assert_eq!(plan.args[9], "--remote-debugging-port=9223");
        assert_eq!(plan.args[10], "--no-startup-window");
    }

    #[test]
    fn chrome_start_mode_and_background_tab_defaults_cover_login() {
        assert_eq!(
            chrome_start_mode(false, true),
            ChromeStartMode::VisibleNonActivating
        );
        assert_eq!(chrome_start_mode(true, false), ChromeStartMode::Hidden);
        assert_eq!(chrome_start_mode(false, false), ChromeStartMode::Direct);

        assert!(resolve_background_tab(None, false, true));
        assert!(resolve_background_tab(None, true, false));
        assert!(!resolve_background_tab(None, false, false));
        assert!(!resolve_background_tab(Some(false), true, true));
        assert!(resolve_background_tab(Some(true), false, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reveal_script_unhides_without_activating() {
        let script = reveal_chrome_without_activation_script("4242");
        assert!(script.contains("whose unix id is 4242"));
        assert!(
            script
                .contains(
                    "if not (visible of (first application process whose unix id is 4242)) then set visible of (first application process whose unix id is 4242) to true"
                )
        );
        // Regression guard: the AppleScript-variable form silently no-ops on
        // current macOS, so the reveal must reference the process inline.
        assert!(!script.contains("askProcess"));
        assert!(!script.contains("activate"));
        assert!(!script.contains("set frontmost"));
    }

    #[test]
    fn chrome_app_bundle_path_rejects_bare_executables() {
        assert!(chrome_app_bundle_path("/usr/bin/google-chrome").is_err());
        assert!(
            chrome_app_bundle_path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
                .is_ok()
        );
    }

    #[test]
    fn session_receipt_declares_background_isolated_tab_capability() {
        let receipt = SessionReceipt::new(0, 0);
        assert!(
            receipt
                .capabilities
                .contains(&BACKGROUND_ISOLATED_TAB_CAPABILITY.to_string())
        );
        assert!(
            receipt
                .capabilities
                .contains(&VERIFIED_MODEL_SELECTION_V3_CAPABILITY.to_string())
        );
        assert_eq!(receipt.schema_version, SESSION_RECEIPT_SCHEMA_VERSION);
    }

    fn response_probe(
        assistant_count: usize,
        generating: bool,
        loaded_large_image_count: usize,
        signature: &str,
    ) -> ResponseDomProbe {
        ResponseDomProbe {
            ownership_token_matches: true,
            provider_url_owned: true,
            url: "https://chatgpt.com/c/response-contract".to_string(),
            conversation_id: "conversation:response-contract".to_string(),
            turn_id: String::new(),
            artifact_ids: Vec::new(),
            user_count: 1,
            assistant_count,
            generation_control_visible: generating,
            content_present: assistant_count > 0,
            content_text_length: if assistant_count > 0 { 1000 } else { 0 },
            provider_failure_visible: false,
            provider_failure_signature: String::new(),
            loaded_large_image_count,
            image_candidates: Vec::new(),
            dom_signature: signature.to_string(),
        }
    }

    fn gemini_image_text_probe(signature: &str) -> ResponseDomProbe {
        let mut probe = response_probe(1, false, 0, signature);
        probe.url = "https://gemini.google.com/app/conv-s05".to_string();
        probe.conversation_id = "conversation:conv-s05".to_string();
        probe.turn_id = "resp-s05".to_string();
        probe.content_present = true;
        probe.content_text_length = "身为一个语言模型，我没办法提供这方面的帮助。".len();
        probe
    }

    #[test]
    fn image_completion_waits_for_loaded_artifact_after_assistant_and_stop_disappear() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 4);

        // Two seconds of a new assistant node with no Stop control is not a
        // completed image response while the expected artifact is absent.
        for _ in 0..4 {
            assert_eq!(
                tracker.observe(response_probe(5, false, 0, "assistant-only")),
                ResponseTrackerDecision::Pending
            );
        }

        assert_eq!(
            tracker.observe(response_probe(5, false, 1, "image-v1")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(response_probe(5, false, 1, "image-v1")),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            tracker.observe(response_probe(5, false, 1, "image-v1")),
            ResponseTrackerDecision::Completed(_)
        ));
        assert_eq!(RESPONSE_REQUIRED_STABLE_PROBES, 3);
        assert_eq!(RESPONSE_POLL_INTERVAL, Duration::from_millis(500));
    }

    #[test]
    fn image_completion_resets_stability_when_dom_signature_changes() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 1);
        assert_eq!(
            tracker.observe(response_probe(2, false, 1, "image-loading")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(response_probe(2, false, 1, "image-final")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(response_probe(2, false, 1, "image-final")),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            tracker.observe(response_probe(2, false, 1, "image-final")),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn text_completion_uses_content_contract_without_requiring_an_image() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Text, 0, 6);
        for expected in [
            ResponseTrackerDecision::Pending,
            ResponseTrackerDecision::Pending,
        ] {
            assert_eq!(
                tracker.observe(response_probe(7, false, 0, "stable-text")),
                expected
            );
        }
        assert!(matches!(
            tracker.observe(response_probe(7, false, 0, "stable-text")),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn text_completion_rejects_short_processing_status_text() {
        // R8: ChatGPT can show a short processing-status text (e.g. "Reading
        // Schema For JSON Deck Plan Validation", ~44 bytes) while the Stop
        // button briefly disappears during attachment processing.  Such a
        // short text must NOT be treated as a completed response.
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Text, 0, 6);
        let mut short_probe = response_probe(7, false, 0, "short-status");
        short_probe.content_text_length = 44; // simulates "Reading Schema..." status text
        // Even after 5 probes (well beyond the 3-probe stability window) the
        // short text should never reach Completed.
        for _ in 0..5 {
            assert_eq!(
                tracker.observe(short_probe.clone()),
                ResponseTrackerDecision::Pending
            );
        }
    }

    #[test]
    fn text_completion_accepts_response_meeting_minimum_length() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Text, 0, 6);
        // A response at exactly the minimum boundary should complete normally
        // after the stability window.
        let mut min_probe = response_probe(7, false, 0, "min-length-text");
        min_probe.content_text_length = MINIMUM_TEXT_RESPONSE_BYTES;
        for _ in 0..(RESPONSE_REQUIRED_STABLE_PROBES - 1) {
            assert_eq!(
                tracker.observe(min_probe.clone()),
                ResponseTrackerDecision::Pending
            );
        }
        assert!(matches!(
            tracker.observe(min_probe),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn attachment_verify_timeout_scales_with_file_count() {
        // R10: 4-file repair requests need more than the 60-second base.
        assert_eq!(
            attachment_verify_timeout_for_count(0),
            Duration::from_secs(60)
        );
        assert_eq!(
            attachment_verify_timeout_for_count(2),
            Duration::from_secs(90)
        );
        assert_eq!(
            attachment_verify_timeout_for_count(4),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn chatgpt_assistant_selector_deduplicates_nested_role_nodes() {
        let selector = Provider::ChatGpt.assistant_selector();
        assert!(selector.starts_with("[data-chatgpt-search-unit-key$=\":assistant\"]"));
        assert!(selector.contains(".agent-turn:not(:has("));
        assert!(selector.contains("[data-message-author-role=\"assistant\"]"));
        assert!(selector.contains(":not(.agent-turn *)"));
        assert!(selector.contains(
            "[data-chatgpt-search-message-ids]:has([data-testid=\"generated-image-gallery\"])"
        ));
        assert!(selector.contains(":not([data-chatgpt-search-unit-key$=\":user\"] *)"));
    }

    #[test]
    fn text_completion_fails_closed_on_assistant_count_change() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Text, 0, 6);

        // The DOM probe must canonicalize one visual turn before it reaches
        // this state machine.  A real count delta remains an identity change
        // for text as well as image tasks, so it must fail closed.
        assert_eq!(
            tracker.observe(response_probe(8, false, 0, "text-final-v1")),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::AssistantCountChanged)
        );
    }

    #[test]
    fn image_provider_rejection_fails_closed_without_waiting_for_timeout() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 0);
        let mut rejected = response_probe(1, false, 0, "provider-rejection");
        rejected.provider_failure_visible = true;
        rejected.provider_failure_signature = "provider-rejection-signature".to_string();
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );
    }

    #[test]
    fn image_provider_rejection_without_assistant_turn_fails_fast() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 0);
        let mut rejected = response_probe(0, false, 0, "no-assistant-yet");
        rejected.provider_failure_visible = true;
        rejected.provider_failure_signature = "provider-alert-too-long".to_string();
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );
    }

    #[test]
    fn text_provider_rejection_without_assistant_turn_fails_fast() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Text, 0, 0);
        let mut rejected = response_probe(0, false, 0, "no-assistant-yet");
        rejected.provider_failure_visible = true;
        rejected.provider_failure_signature = "provider-alert-message-too-long".to_string();
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );
    }

    #[test]
    fn gemini_image_provider_rejection_fails_on_the_third_probe() {
        let mut tracker = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Image,
            0,
            0,
        );
        let mut rejected = gemini_image_text_probe("gemini-refusal-dom");
        rejected.provider_failure_visible = true;
        rejected.provider_failure_signature = "gemini-refusal-signature".to_string();
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(rejected),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );
    }

    #[test]
    fn gemini_image_text_only_stall_fails_at_ninety_probes_and_resets_on_change() {
        let mut stalled = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Image,
            0,
            0,
        );
        let text_only = gemini_image_text_probe("gemini-text-only");
        for probe_index in 1..GEMINI_IMAGE_TEXT_ONLY_STALL_PROBES {
            assert_eq!(
                stalled.observe(text_only.clone()),
                ResponseTrackerDecision::Pending,
                "probe {probe_index} must remain pending"
            );
        }
        assert_eq!(
            stalled.observe(text_only),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );

        let mut resetting = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Image,
            0,
            0,
        );
        for _ in 0..5 {
            assert_eq!(
                resetting.observe(gemini_image_text_probe("gemini-text-stable")),
                ResponseTrackerDecision::Pending
            );
        }
        assert_eq!(resetting.text_only_stall_probes, 5);
        assert_eq!(
            resetting.observe(gemini_image_text_probe("gemini-text-changed")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(resetting.text_only_stall_probes, 1);
        let mut generating = gemini_image_text_probe("gemini-text-changed");
        generating.generation_control_visible = true;
        assert_eq!(
            resetting.observe(generating),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(resetting.text_only_stall_probes, 0);
        assert_eq!(resetting.text_only_stall_signature, None);

        let mut chatgpt = ResponseCompletionTracker::new_for_provider(
            Provider::ChatGpt,
            ExpectedOutputType::Image,
            0,
            0,
        );
        for _ in 0..GEMINI_IMAGE_TEXT_ONLY_STALL_PROBES {
            assert_eq!(
                chatgpt.observe(gemini_image_text_probe("chatgpt-text-only")),
                ResponseTrackerDecision::Pending
            );
        }

        let mut gemini_text = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Text,
            0,
            0,
        );
        let mut text_output = gemini_image_text_probe("gemini-text-output");
        text_output.content_text_length = 1000;
        assert_eq!(
            gemini_text.observe(text_output.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            gemini_text.observe(text_output.clone()),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            gemini_text.observe(text_output),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn response_completion_fails_closed_on_ownership_url_or_assistant_interference() {
        let mut ownership = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut lost = response_probe(3, false, 1, "ready");
        lost.ownership_token_matches = false;
        assert_eq!(
            ownership.observe(lost),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::PageOwnershipChanged)
        );

        let mut count = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        assert_eq!(
            count.observe(response_probe(4, false, 1, "other-response")),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::AssistantCountChanged)
        );

        let mut extra_user = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut manually_submitted = response_probe(3, false, 1, "other-prompt-response");
        manually_submitted.user_count = 2;
        assert_eq!(
            extra_user.observe(manually_submitted),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );

        let mut url = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        assert_eq!(
            url.observe(response_probe(3, false, 1, "ready")),
            ResponseTrackerDecision::Pending
        );
        let mut navigated = response_probe(3, false, 1, "ready");
        navigated.url = "https://chatgpt.com/c/different-conversation".to_string();
        navigated.conversation_id = "conversation:different-conversation".to_string();
        assert_eq!(
            url.observe(navigated),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::PageUrlChanged)
        );

        let mut new_chat = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut home_shell = response_probe(3, false, 0, "assistant-shell");
        home_shell.url = "https://chatgpt.com/".to_string();
        home_shell.conversation_id = "home:https://chatgpt.com".to_string();
        assert_eq!(
            new_chat.observe(home_shell),
            ResponseTrackerDecision::Pending
        );
        let mut conversation_shell = response_probe(3, false, 0, "assistant-shell");
        conversation_shell.url = "https://chatgpt.com/c/new-conversation".to_string();
        conversation_shell.conversation_id = "conversation:new-conversation".to_string();
        assert_eq!(
            new_chat.observe(conversation_shell),
            ResponseTrackerDecision::Pending
        );

        let mut web_chat = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut web_shell = response_probe(3, false, 0, "assistant-shell");
        web_shell.conversation_id = "conversation:WEB:temporary".to_string();
        assert_eq!(
            web_chat.observe(web_shell),
            ResponseTrackerDecision::Pending
        );
        let mut uuid_shell = response_probe(3, false, 0, "assistant-shell");
        uuid_shell.conversation_id = "conversation:canonical-uuid".to_string();
        assert_eq!(
            web_chat.observe(uuid_shell),
            ResponseTrackerDecision::Pending
        );

        let mut regenerated = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        assert_eq!(
            regenerated.observe(response_probe(3, false, 0, "assistant-shell")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            regenerated.observe(response_probe(3, true, 0, "manual-regeneration")),
            ResponseTrackerDecision::Pending
        );

        let mut remounted_stop = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        assert_eq!(
            remounted_stop.observe(response_probe(3, false, 0, "assistant-shell")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            remounted_stop.observe(response_probe(3, true, 0, "assistant-shell")),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            remounted_stop.observe(response_probe(3, false, 1, "image-v1")),
            ResponseTrackerDecision::Pending
        );

        let mut timeout = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        assert_eq!(
            timeout.timeout(),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ResponseTimeout)
        );
    }

    #[test]
    fn response_completion_uses_semantic_turn_and_artifact_identity() {
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut shell = response_probe(3, false, 0, "shell");
        shell.turn_id = "turn-1".to_string();
        assert_eq!(tracker.observe(shell), ResponseTrackerDecision::Pending);

        let mut remounted_stop = response_probe(3, true, 0, "shell-mutated");
        remounted_stop.turn_id = "turn-1".to_string();
        assert_eq!(
            tracker.observe(remounted_stop),
            ResponseTrackerDecision::Pending
        );

        // During active generation the DOM legitimately evolves: turn_id
        // and artifact_ids change as the image artifact is created.  This
        // must be Pending, not a terminal ResponseIdentityChanged.
        let mut generating_evolved = response_probe(3, true, 0, "shell-mutated-2");
        generating_evolved.turn_id = "turn-2".to_string();
        generating_evolved.artifact_ids = vec!["image-artifact-1".to_string()];
        assert_eq!(
            tracker.observe(generating_evolved),
            ResponseTrackerDecision::Pending
        );

        let mut image = response_probe(3, false, 1, "image-v1");
        image.turn_id = "turn-2".to_string();
        image.artifact_ids = vec!["image-artifact-1".to_string()];
        assert_eq!(
            tracker.observe(image.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(image.clone()),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            tracker.observe(image),
            ResponseTrackerDecision::Completed(_)
        ));

        let mut changed_turn = response_probe(3, false, 1, "image-v2");
        changed_turn.turn_id = "turn-2".to_string();
        changed_turn.artifact_ids = vec!["image-artifact-2".to_string()];
        let mut identity_tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);
        let mut first = response_probe(3, false, 1, "image-v1");
        first.turn_id = "turn-1".to_string();
        first.artifact_ids = vec!["image-artifact-1".to_string()];
        assert_eq!(
            identity_tracker.observe(first),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            identity_tracker.observe(changed_turn),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );
    }

    #[test]
    fn generation_allows_turn_and_artifact_evolution() {
        // Regression: ChatGPT was still generating an image (Stop button
        // visible) when turn_id / artifact_ids evolved.  The tracker must
        // treat this as Pending, not a terminal ResponseIdentityChanged.
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);

        // Assistant shell appears with turn-1, no generation yet.
        let mut shell = response_probe(3, false, 0, "shell");
        shell.turn_id = "turn-1".to_string();
        assert_eq!(tracker.observe(shell), ResponseTrackerDecision::Pending);

        // Generation starts; turn_id stays the same.
        let mut generating = response_probe(3, true, 0, "shell-generating");
        generating.turn_id = "turn-1".to_string();
        assert_eq!(
            tracker.observe(generating),
            ResponseTrackerDecision::Pending
        );

        // During generation, turn_id changes to turn-2 and an artifact appears.
        // This is legitimate DOM evolution during image generation.
        let mut evolved = response_probe(3, true, 0, "shell-evolved");
        evolved.turn_id = "turn-2".to_string();
        evolved.artifact_ids = vec!["image-artifact-1".to_string()];
        assert_eq!(tracker.observe(evolved), ResponseTrackerDecision::Pending);

        // Generation continues; artifact_ids grow (second image element).
        let mut more_artifacts = response_probe(3, true, 0, "shell-more-artifacts");
        more_artifacts.turn_id = "turn-2".to_string();
        more_artifacts.artifact_ids = vec![
            "image-artifact-1".to_string(),
            "image-artifact-2".to_string(),
        ];
        assert_eq!(
            tracker.observe(more_artifacts),
            ResponseTrackerDecision::Pending
        );

        // Generation stops; the loaded image is now present with the latest
        // identity.  Stability window must accumulate before Completed.
        let mut image_ready = response_probe(3, false, 1, "image-final");
        image_ready.turn_id = "turn-2".to_string();
        image_ready.artifact_ids = vec![
            "image-artifact-1".to_string(),
            "image-artifact-2".to_string(),
        ];
        assert_eq!(
            tracker.observe(image_ready.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(image_ready.clone()),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            tracker.observe(image_ready),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn post_generation_dom_re_render_does_not_fail_as_identity_change() {
        // Regression (S08): ChatGPT re-renders the response DOM when
        // generation finishes (Stop disappears).  turn_id and/or
        // artifact_ids can change at this transition.  The tracker must
        // absorb the one-time post-generation identity evolution instead
        // of declaring ResponseIdentityChanged, because the image is
        // already present and the response is legitimately complete.
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);

        // Assistant shell with no image, no Stop.
        let mut shell = response_probe(3, false, 0, "shell");
        shell.turn_id = "turn-gen-1".to_string();
        assert_eq!(tracker.observe(shell), ResponseTrackerDecision::Pending);

        // Generation starts; Stop visible, image being created.
        let mut generating = response_probe(3, true, 0, "generating");
        generating.turn_id = "turn-gen-1".to_string();
        generating.artifact_ids = vec!["img-partial".to_string()];
        assert_eq!(
            tracker.observe(generating),
            ResponseTrackerDecision::Pending
        );

        // Generation finishes: Stop disappears, DOM re-renders with a new
        // turn_id and finalised artifact_ids, and the image is now loaded.
        let mut done = response_probe(3, false, 1, "image-final");
        done.turn_id = "turn-done-2".to_string();
        done.artifact_ids = vec!["img-final".to_string()];
        // This must NOT be ResponseIdentityChanged — it should be Pending
        // (first stability probe after the post-generation transition).
        assert_eq!(
            tracker.observe(done.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(done.clone()),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            tracker.observe(done),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn post_generation_identity_change_after_stable_is_still_caught() {
        // After the post-generation transition absorbs one identity change,
        // subsequent identity changes must still be caught as
        // ResponseIdentityChanged.
        let mut tracker = ResponseCompletionTracker::new(ExpectedOutputType::Image, 0, 2);

        let mut generating = response_probe(3, true, 0, "generating");
        generating.turn_id = "turn-A".to_string();
        generating.artifact_ids = vec!["img-A".to_string()];
        assert_eq!(
            tracker.observe(generating),
            ResponseTrackerDecision::Pending
        );

        // Post-generation transition: identity changes to turn-B.
        let mut done = response_probe(3, false, 1, "image-final");
        done.turn_id = "turn-B".to_string();
        done.artifact_ids = vec!["img-B".to_string()];
        assert_eq!(
            tracker.observe(done.clone()),
            ResponseTrackerDecision::Pending
        );

        // A further identity change (turn-C) is still caught.
        let mut changed = response_probe(3, false, 1, "image-v2");
        changed.turn_id = "turn-C".to_string();
        changed.artifact_ids = vec!["img-C".to_string()];
        assert_eq!(
            tracker.observe(changed),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );
    }

    #[test]
    fn strict_image_download_rejects_zero_and_download_errors() {
        assert_eq!(
            enforce_download_contract(ExpectedOutputType::Image, Ok(2)).unwrap(),
            2
        );
        assert_eq!(
            enforce_download_contract(ExpectedOutputType::Image, Ok(0)).unwrap_err(),
            ResponseFailureCode::ImageDownloadEmpty
        );
        assert_eq!(
            enforce_download_contract(
                ExpectedOutputType::Image,
                Err(ImageDownloadError::DownloadFailed(
                    "PRIVATE DOWNLOAD DETAILS".to_string()
                ))
            )
            .unwrap_err(),
            ResponseFailureCode::ImageDownloadFailed
        );
    }

    #[test]
    fn gemini_rollback_failure_is_narrowed_to_actionable_default_cli_detail() {
        let rollback_output = Command::new("node")
            .arg("-e")
            .arg(
                r#"const payload = {
  ok: false,
  error: 'publish_rollback_incomplete',
  remaining_backups: [{ target_path: '/tmp/target.png', backup_path: '/tmp/.target.png.bak' }],
  uncleaned_targets: ['/tmp/new.png']
};
process.stdout.write(JSON.stringify(payload));
process.stderr.write('UNRELATED STDERR NOISE\n');
process.exitCode = 1;"#,
            )
            .output()
            .expect("run rollback failure node stub");
        let rollback_error = interpret_gemini_download_output(&rollback_output, false)
            .expect_err("rollback stdout must be recognized");
        let detail = match rollback_error {
            ImageDownloadError::PublishRollbackIncomplete(detail) => detail,
            other => panic!("unexpected rollback error: {other:?}"),
        };
        assert!(detail.contains("/tmp/.target.png.bak -> /tmp/target.png"));
        assert!(detail.contains("uncleaned targets: /tmp/new.png"));
        assert!(!detail.contains("UNRELATED STDERR NOISE"));

        let code = enforce_download_contract(
            ExpectedOutputType::Image,
            Err(ImageDownloadError::PublishRollbackIncomplete(
                detail.clone(),
            )),
        )
        .unwrap_err();
        assert_eq!(code, ResponseFailureCode::ImageDownloadFailed);
        let message = format_verified_image_download_failure(code, Some(&detail));
        assert!(message.contains("(image_download_failed): publish_rollback_incomplete"));
        assert!(message.contains("/tmp/.target.png.bak -> /tmp/target.png"));
        assert!(message.contains("uncleaned targets: /tmp/new.png"));
        assert!(!message.contains("UNRELATED STDERR NOISE"));

        let generic_output = Command::new("node")
            .arg("-e")
            .arg("process.stderr.write('GENERIC STDERR NOISE\\n'); process.exitCode = 1;")
            .output()
            .expect("run generic failure node stub");
        let generic_error = interpret_gemini_download_output(&generic_output, false)
            .expect_err("generic failure must remain an error");
        assert_eq!(
            generic_error,
            ImageDownloadError::DownloadFailed("Gemini safe image download failed".to_string())
        );
        let generic_message =
            format_verified_image_download_failure(ResponseFailureCode::ImageDownloadFailed, None);
        assert_eq!(
            generic_message,
            "Verified image response download failed (image_download_failed)"
        );
        assert!(!generic_message.contains("GENERIC STDERR NOISE"));

        assert!(parse_gemini_rollback_recovery_summary(b"not-json").is_none());
        assert!(
            parse_gemini_rollback_recovery_summary(
                br#"{"ok":false,"error":"publish_rollback_incomplete","remaining_backups":[],"uncleaned_targets":[]}"#
            )
            .is_none()
        );
    }

    #[test]
    fn gemini_rollback_failure_survives_receipt_audit_failure_and_pipe_backpressure() {
        let detail = "publish_rollback_incomplete; remaining backups: \
/tmp/.pipe-target-0000.png.bak -> /tmp/pipe-target-0000.png, \
/tmp/.pipe-target-1999.png.bak -> /tmp/pipe-target-1999.png; \
uncleaned targets: /tmp/pipe-uncleaned.png";
        let receipt_failure = format_image_download_receipt_audit_failure(Some(detail));
        assert!(receipt_failure.contains("Image download failed, and receipt audit also failed"));
        assert!(
            receipt_failure.contains("/tmp/.pipe-target-0000.png.bak -> /tmp/pipe-target-0000.png")
        );
        assert!(
            receipt_failure.contains("/tmp/.pipe-target-1999.png.bak -> /tmp/pipe-target-1999.png")
        );
        assert!(receipt_failure.contains("uncleaned targets: /tmp/pipe-uncleaned.png"));
        assert_eq!(
            format_image_download_receipt_audit_failure(None),
            "Image download failed, and receipt audit also failed"
        );

        let download_module = serde_json::to_string(&format!(
            "{}/src/gemini_download.js",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let js = r#"
const { writeStreamFlushed } = require(__DOWNLOAD_MODULE__);
const backups = Array.from({ length: 2000 }, (_, index) => {
  const suffix = String(index).padStart(4, '0');
  return {
    target_path: `/tmp/pipe-target-${suffix}.png`,
    backup_path: `/tmp/.pipe-target-${suffix}.png.bak`,
  };
});
const payload = JSON.stringify({
  ok: false,
  error: 'publish_rollback_incomplete',
  remaining_backups: backups,
  uncleaned_targets: ['/tmp/pipe-uncleaned.png'],
});
process.stderr.write('UNRELATED STDERR NOISE\n');
writeStreamFlushed(process.stdout, payload)
  .then(() => { process.exitCode = 1; })
  .catch(() => { process.exitCode = 1; });
"#
        .replace("__DOWNLOAD_MODULE__", &download_module);
        let output = Command::new("node")
            .arg("-e")
            .arg(js)
            .env("ASK_BRIDGE_DOWNLOAD_NO_AUTORUN", "1")
            .output()
            .expect("run pipe backpressure node stub");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.len() > 128 * 1024);

        let rollback_error = interpret_gemini_download_output(&output, false)
            .expect_err("large rollback stdout must be recognized");
        let detail = match rollback_error {
            ImageDownloadError::PublishRollbackIncomplete(detail) => detail,
            other => panic!("unexpected pipe rollback error: {other:?}"),
        };
        assert!(detail.contains("/tmp/.pipe-target-0000.png.bak -> /tmp/pipe-target-0000.png"));
        assert!(detail.contains("/tmp/.pipe-target-1999.png.bak -> /tmp/pipe-target-1999.png"));
        assert!(!detail.contains("UNRELATED STDERR NOISE"));

        let code = enforce_download_contract(
            ExpectedOutputType::Image,
            Err(ImageDownloadError::PublishRollbackIncomplete(
                detail.clone(),
            )),
        )
        .unwrap_err();
        assert_eq!(code, ResponseFailureCode::ImageDownloadFailed);
        let message = format_verified_image_download_failure(code, Some(&detail));
        assert!(message.contains("(image_download_failed): publish_rollback_incomplete"));
        assert!(message.contains("/tmp/.pipe-target-0000.png.bak -> /tmp/pipe-target-0000.png"));
        assert!(message.contains("/tmp/.pipe-target-1999.png.bak -> /tmp/pipe-target-1999.png"));
        assert!(!message.contains("UNRELATED STDERR NOISE"));
        let receipt_failure = format_image_download_receipt_audit_failure(Some(&detail));
        assert!(receipt_failure.contains("receipt audit also failed"));
        assert!(
            receipt_failure.contains("/tmp/.pipe-target-0000.png.bak -> /tmp/pipe-target-0000.png")
        );
        assert!(
            receipt_failure.contains("/tmp/.pipe-target-1999.png.bak -> /tmp/pipe-target-1999.png")
        );
        assert!(!receipt_failure.contains("UNRELATED STDERR NOISE"));
    }

    #[test]
    fn response_receipt_fields_are_additive_and_low_sensitivity() {
        let root = make_test_dir("response_receipt_privacy");
        let path = root.join("receipt.json");
        let canary = "PRIVATE-PROMPT-URL-FILENAME-DOM";
        write_private_json(
            &path,
            &SessionReceipt::new_for_output(0, 0, ExpectedOutputType::Image),
        )
        .unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::AttachmentsVerified).unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::PromptIntentRecorded).unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::PromptSubmitted).unwrap();
        record_session_response_outcome(
            &path,
            ResponseCompletion::Unknown,
            0,
            Some(ResponseFailureCode::ResponseTimeout),
        )
        .unwrap();

        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(receipt.expected_output_type, ExpectedOutputType::Image);
        assert_eq!(receipt.response_completion, ResponseCompletion::Unknown);
        assert_eq!(receipt.downloaded_image_count, 0);
        assert_eq!(
            receipt.response_failure_code,
            Some(ResponseFailureCode::ResponseTimeout)
        );
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains(canary));
        for forbidden in [
            "prompt",
            "response_content",
            "url",
            "file_name",
            "dom",
            "semantic_label",
        ] {
            assert!(!json.contains(&format!("\"{forbidden}\"")));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pre_submit_interference_stays_safe_but_post_submit_interference_is_unknown() {
        let safe_root = make_test_dir("pre_submit_interference");
        let safe_path = safe_root.join("receipt.json");
        write_private_json(&safe_path, &SessionReceipt::new(0, 0)).unwrap();
        let submit_count = std::cell::Cell::new(0);
        let result = execute_verified_prompt_submission(
            Some(&safe_path),
            || Ok(()),
            || Err::<usize, _>("owned page changed before submit".to_string()),
            || {
                submit_count.set(submit_count.get() + 1);
                Ok("submitted".to_string())
            },
        );
        assert!(result.is_err());
        assert_eq!(submit_count.get(), 0);
        let safe = read_session_receipt(&safe_path).unwrap();
        assert_eq!(safe.prompt_submission, PromptSubmission::NotStarted);
        assert_eq!(safe.response_completion, ResponseCompletion::Pending);

        let unknown_root = make_test_dir("post_submit_interference");
        let unknown_path = unknown_root.join("receipt.json");
        write_private_json(
            &unknown_path,
            &SessionReceipt::new_for_output(0, 0, ExpectedOutputType::Image),
        )
        .unwrap();
        let submitted = execute_verified_prompt_submission(
            Some(&unknown_path),
            || Ok(()),
            || Ok(2usize),
            || Ok("submitted".to_string()),
        )
        .unwrap();
        assert_eq!(submitted.0, 2);
        record_session_response_outcome(
            &unknown_path,
            ResponseCompletion::Unknown,
            0,
            Some(ResponseFailureCode::PageOwnershipChanged),
        )
        .unwrap();
        let unknown = read_session_receipt(&unknown_path).unwrap();
        assert_eq!(unknown.prompt_submission, PromptSubmission::Submitted);
        assert_eq!(unknown.response_completion, ResponseCompletion::Unknown);

        std::fs::remove_dir_all(safe_root).unwrap();
        std::fs::remove_dir_all(unknown_root).unwrap();
    }

    #[test]
    fn provider_rejection_during_submission_records_the_typed_failure() {
        let root = make_test_dir("provider_rejected_submission");
        let path = root.join("receipt.json");
        write_private_json(
            &path,
            &SessionReceipt::new_for_output(0, 0, ExpectedOutputType::Image),
        )
        .unwrap();
        let result = execute_verified_prompt_submission(
            Some(&path),
            || Ok(()),
            || Ok(1usize),
            || {
                Err(PromptSubmissionFailure::provider_rejected(
                    "message too long",
                ))
            },
        );
        assert!(result.is_err());
        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(receipt.prompt_submission, PromptSubmission::IntentRecorded);
        assert_eq!(receipt.response_completion, ResponseCompletion::Unknown);
        assert_eq!(
            receipt.response_failure_code,
            Some(ResponseFailureCode::ProviderRejected)
        );
        assert_eq!(
            receipt.failure_code.as_deref(),
            Some(PROMPT_SUBMISSION_UNKNOWN_FAILURE_CODE)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn response_probe_contract_checks_token_controls_large_images_and_dom_signature() {
        let baseline = ResponseBaseline {
            initial_user_count: 2,
            initial_assistant_count: 3,
            ownership_token: "00000000-0000-4000-8000-000000000003".to_string(),
        };
        let script = build_response_probe_script(Provider::ChatGpt, &baseline).unwrap();
        assert!(script.contains("__ask_bridge_response_owner_v1"));
        assert!(script.contains("generation_control_visible"));
        assert!(script.contains("[data-talvt-turn-state]"));
        assert!(script.contains("latestTurnState === 'in_progress'"));
        assert!(script.contains("user_count"));
        assert!(script.contains("img.complete"));
        assert!(script.contains("const minimumImageDimension = 256"));
        assert!(script.contains("naturalWidth < minimumImageDimension"));
        assert!(script.contains("naturalHeight < minimumImageDimension"));
        assert!(script.contains("dom_signature"));
        assert!(script.contains("provider_failure_visible"));
        assert!(script.contains("provider_failure_signature"));
        assert!(script.contains(r#"[role="alert"]"#));
        assert!(script.contains("你提交的訊息太長"));
        assert!(script.contains("conversation_id"));
        assert!(script.contains("turn_id"));
        assert!(script.contains("[data-turn-key]"));
        assert!(script.contains("artifact_ids"));
        assert!(script.contains("data-chatgpt-selection-message-id"));
        assert!(script.contains("window.location.origin"));
        assert!(!script.contains("__TOKEN__"));
        assert!(!script.contains("__ASSISTANT_SELECTOR__"));
        assert!(!script.contains("__USER_SELECTOR__"));
    }

    #[test]
    fn gemini_response_probe_detects_short_refusal_without_matching_long_or_json_outputs() {
        let script = build_response_probe_script(
            Provider::Gemini,
            &ResponseBaseline {
                initial_user_count: 0,
                initial_assistant_count: 0,
                ownership_token: "response-token".to_string(),
            },
        )
        .unwrap();
        assert!(script.contains("geminiRefusalPattern"));
        assert!(script.contains("身为一个语言模型"));
        assert!(script.contains("身為一個語言模型"));
        assert!(script.contains("as (?:an? )?(?:ai )?language model"));
        assert!(script.contains("normalizedLatestBody.length <= 400"));
        assert!(script.contains("!normalizedLatestBody.startsWith('{')"));

        let s05 = "Gemini 說了\n\n身为一个语言模型，我没办法提供这方面的帮助。";
        let long_output = format!("{s05}{}", "。".repeat(401));
        let json_output = format!(
            "  \n  Gemini 說了\n\n{}",
            serde_json::json!({ "message": s05 })
        );
        let probe_source = serde_json::to_string(&script).unwrap();
        let texts = serde_json::to_string(&serde_json::json!({
            "s05": s05,
            "long": long_output,
            "json": json_output,
        }))
        .unwrap();
        let js = r#"
const vm = require('node:vm');
const probeSource = __PROBE_SOURCE__;
const texts = __TEXTS__;
const runProbe = (text) => {
  const turnScope = {
    tagName: 'DIV',
    innerHTML: text,
    children: [],
    childNodes: [],
    classList: [],
    getAttribute(name) {
      return name === 'data-turn-key' ? 'resp-s05' : '';
    },
    closest(selector) {
      return selector === '[data-turn-key]' ? turnScope : null;
    },
    querySelector() { return null; },
    querySelectorAll() { return []; },
  };
  const response = {
    tagName: 'MODEL-RESPONSE',
    textContent: text,
    innerHTML: text,
    children: [],
    childNodes: [],
    classList: [],
    getAttribute(name) {
      if (name === 'data-response-id') return 'resp-s05';
      if (name === 'aria-busy' || name === 'data-loading') return 'false';
      return '';
    },
    closest(selector) {
      if (selector === 'model-response') return response;
      if (selector === '[data-turn-key]') return turnScope;
      return null;
    },
    querySelector() { return null; },
    querySelectorAll() { return []; },
    getBoundingClientRect: () => ({ width: 600, height: 100 }),
  };
  const userQuery = {
    tagName: 'USER-QUERY',
    textContent: 'make an image',
    innerHTML: 'make an image',
    closest(selector) {
      return selector === '[data-turn-key]' ? turnScope : null;
    },
    querySelectorAll() { return []; },
  };
  const document = {
    querySelector: () => null,
    querySelectorAll(selector) {
      if (selector === 'model-response') return [response];
      if (selector === 'user-query') return [userQuery];
      return [];
    },
  };
  return vm.runInNewContext(probeSource, {
    URL,
    document,
    window: {
      location: {
        origin: 'https://gemini.google.com',
        pathname: '/app/conv-s05',
        href: 'https://gemini.google.com/app/conv-s05',
      },
      document,
      __ask_bridge_response_owner_v1: 'response-token',
      getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
    },
  })();
};
const results = {};
for (const [name, text] of Object.entries(texts)) {
  results[name] = runProbe(text);
}
console.log(JSON.stringify(results));
"#
        .replace("__PROBE_SOURCE__", &probe_source)
        .replace("__TEXTS__", &texts);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run Gemini refusal probe test");
        assert!(
            output.status.success(),
            "node Gemini refusal probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse Gemini refusal probe output");
        assert_eq!(
            parsed["s05"]["provider_failure_visible"], true,
            "parsed={parsed}"
        );
        assert!(
            parsed["s05"]["provider_failure_signature"]
                .as_str()
                .is_some_and(|signature| !signature.is_empty()),
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["s05"]["generation_control_visible"], false,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["long"]["provider_failure_visible"], false,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["json"]["provider_failure_visible"], false,
            "parsed={parsed}"
        );
    }

    #[test]
    fn chatgpt_response_probe_detects_short_refusal_without_generation_or_json_false_positives() {
        let script = build_response_probe_script(
            Provider::ChatGpt,
            &ResponseBaseline {
                initial_user_count: 0,
                initial_assistant_count: 0,
                ownership_token: "response-token".to_string(),
            },
        )
        .unwrap();
        assert!(script.contains("chatGptRefusalPattern"));
        assert!(script.contains("generationTransitionPattern"));
        assert!(script.contains("generationControlVisible"));
        assert!(script.contains("normalizedLatestBody.length <= 400"));
        assert!(script.contains("!normalizedLatestBody.startsWith('{')"));

        let refusal = "I can't generate that image.";
        let texts = serde_json::to_string(&serde_json::json!({
            "refusal": refusal,
            "zh_refusal": "無法為你生成這張圖片。",
            "transition": "正在建立圖像，error creating image",
            "json": serde_json::json!({ "message": refusal }).to_string(),
            "long": format!("{refusal}{}", "。".repeat(401)),
        }))
        .unwrap();
        let probe_source = serde_json::to_string(&script).unwrap();
        let assistant_selector =
            serde_json::to_string(Provider::ChatGpt.assistant_selector()).unwrap();
        let user_selector = serde_json::to_string(Provider::ChatGpt.user_selector()).unwrap();
        let js = r#"
const vm = require('node:vm');
const probeSource = __PROBE_SOURCE__;
const assistantSelector = __ASSISTANT_SELECTOR__;
const userSelector = __USER_SELECTOR__;
const texts = __TEXTS__;
const makeTurnNode = (text, turnKey) => {
  const node = {
    tagName: 'DIV',
    textContent: text,
    innerText: text,
    innerHTML: text,
    children: [],
    childNodes: [],
    classList: [],
    getAttribute(name) {
      if (name === 'data-turn-key') return turnKey;
      if (name === 'data-turn-id') return `turn-${turnKey}`;
      if (name === 'data-chatgpt-selection-message-id') return `message-${turnKey}`;
      return '';
    },
    closest(selector) {
      return selector === '[data-turn-key]' ? node : null;
    },
    querySelector() { return null; },
    querySelectorAll() { return []; },
    getBoundingClientRect: () => ({ width: 600, height: 100 }),
  };
  return node;
};
const runProbe = (text) => {
  const assistant = makeTurnNode(text, 'assistant-refusal');
  const user = makeTurnNode('make an image', 'user-refusal');
  const document = {
    querySelector: () => null,
    querySelectorAll(selector) {
      if (selector === assistantSelector) return [assistant];
      if (selector === userSelector) return [user];
      return [];
    },
  };
  return vm.runInNewContext(probeSource, {
    URL,
    document,
    window: {
      location: {
        origin: 'https://chatgpt.com',
        pathname: '/c/conv-chatgpt-refusal',
        href: 'https://chatgpt.com/c/conv-chatgpt-refusal',
      },
      document,
      __ask_bridge_response_owner_v1: 'response-token',
      getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
    },
  })();
};
const results = {};
for (const [name, text] of Object.entries(texts)) {
  results[name] = runProbe(text);
}
console.log(JSON.stringify(results));
"#
        .replace("__PROBE_SOURCE__", &probe_source)
        .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
        .replace("__USER_SELECTOR__", &user_selector)
        .replace("__TEXTS__", &texts);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run ChatGPT refusal probe test");
        assert!(
            output.status.success(),
            "node ChatGPT refusal probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse ChatGPT refusal probe output");
        for key in ["refusal", "zh_refusal"] {
            assert_eq!(
                parsed[key]["provider_failure_visible"], true,
                "parsed={parsed}"
            );
            assert_eq!(
                parsed[key]["generation_control_visible"], false,
                "parsed={parsed}"
            );
        }
        for key in ["transition", "json", "long"] {
            assert_eq!(
                parsed[key]["provider_failure_visible"], false,
                "parsed={parsed}"
            );
        }
    }

    #[test]
    fn chatgpt_response_probe_detects_turn_level_image_generation_failure_without_assistant_node() {
        let script = build_response_probe_script(
            Provider::ChatGpt,
            &ResponseBaseline {
                initial_user_count: 0,
                initial_assistant_count: 0,
                ownership_token: "response-token".to_string(),
            },
        )
        .unwrap();
        assert!(script.contains("chatGptTurnFailurePattern"));
        for failure_text in [
            "圖像生成失敗",
            "图像生成失败",
            "image generation failed",
            "failed to generate (?:an? )?image",
            "something went wrong",
            "出了點問題",
            "出了点问题",
        ] {
            assert!(
                script.contains(failure_text),
                "missing failure text: {failure_text}"
            );
        }

        let probe_source = serde_json::to_string(&script).unwrap();
        let assistant_selector =
            serde_json::to_string(Provider::ChatGpt.assistant_selector()).unwrap();
        let user_selector = serde_json::to_string(Provider::ChatGpt.user_selector()).unwrap();
        let js = r#"
const vm = require('node:vm');
const probeSource = __PROBE_SOURCE__;
const assistantSelector = __ASSISTANT_SELECTOR__;
const userSelector = __USER_SELECTOR__;
const makeTurnNode = (text, turnKey, image) => {
  const node = {
    tagName: 'DIV',
    textContent: text,
    innerText: text,
    innerHTML: text,
    children: [],
    childNodes: [],
    classList: [],
    getAttribute(name) {
      if (name === 'data-turn-key') return turnKey;
      if (name === 'data-turn-id') return `turn-${turnKey}`;
      if (name === 'data-chatgpt-selection-message-id') return `message-${turnKey}`;
      return '';
    },
    closest(selector) {
      return selector === '[data-turn-key]' ? node : null;
    },
    querySelector() { return null; },
    querySelectorAll(selector) {
      return selector === 'img' && image ? [image] : [];
    },
    getBoundingClientRect: () => ({ width: 600, height: 100 }),
  };
  return node;
};
const makeChild = (text, boundary) => ({
  innerText: text,
  textContent: text,
  matches() { return false; },
  querySelector(selector) {
    if (boundary === 'user' && selector.includes('user')) return {};
    if (boundary === 'assistant'
        && (selector.includes('assistant') || selector.includes('generated-image-gallery'))) {
      return {};
    }
    return null;
  },
  getBoundingClientRect: () => ({ width: 600, height: 100 }),
});
const makeTurnRoot = (state, children) => ({
  getAttribute(name) {
    return name === 'data-talvt-turn-state' ? state : '';
  },
  children,
});
const makeProbe = ({ state, children, assistantText = '', image = null }) => {
  const turnRoot = makeTurnRoot(state, children);
  const user = makeTurnNode('make an image', 'user-turn');
  const assistant = assistantText || image
    ? makeTurnNode(assistantText, 'assistant-turn', image)
    : null;
  const document = {
    querySelector: () => null,
    querySelectorAll(selector) {
      if (selector === '[data-talvt-turn-state]') return [turnRoot];
      if (selector === assistantSelector) return assistant ? [assistant] : [];
      if (selector === userSelector) return [user];
      return [];
    },
  };
  return vm.runInNewContext(probeSource, {
    URL,
    document,
    window: {
      location: {
        origin: 'https://chatgpt.com',
        pathname: '/c/conv-image-failed',
        href: 'https://chatgpt.com/c/conv-image-failed',
      },
      document,
      __ask_bridge_response_owner_v1: 'response-token',
      getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
    },
  })();
};
const image = {
  complete: true,
  naturalWidth: 512,
  naturalHeight: 512,
  currentSrc: 'https://chatgpt.com/generated-image.png',
  src: 'https://chatgpt.com/generated-image.png',
};
const failureChildren = [
  makeChild('make an image', 'user'),
  makeChild('圖像生成失敗\n再試一次'),
];
const results = {
  failure_zh: makeProbe({ state: 'complete', children: failureChildren }),
  failure_en: makeProbe({
    state: 'complete',
    children: [makeChild('make an image', 'user'), makeChild('Image generation failed\nTry again')],
  }),
  injection: makeProbe({
    state: 'complete',
    children: [makeChild('圖像生成失敗\n再試一次', 'user'), makeChild('')],
  }),
  normal: makeProbe({
    state: 'complete',
    assistantText: '正常完成',
    children: [makeChild('正常完成', 'assistant'), makeChild(''), makeChild('')],
  }),
  in_progress: makeProbe({ state: 'in_progress', children: failureChildren }),
  loaded_image: makeProbe({
    state: 'complete',
    image,
    children: failureChildren,
  }),
  transition: makeProbe({
    state: 'complete',
    children: [makeChild('make an image', 'user'), makeChild('正在建立圖像，error creating image')],
  }),
};
console.log(JSON.stringify(results));
"#
        .replace("__PROBE_SOURCE__", &probe_source)
        .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
        .replace("__USER_SELECTOR__", &user_selector);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run ChatGPT turn-level image failure probe test");
        assert!(
            output.status.success(),
            "node ChatGPT turn-level image failure probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("parse ChatGPT turn-level image failure probe output");
        for key in ["failure_zh", "failure_en"] {
            assert_eq!(
                parsed[key]["provider_failure_visible"], true,
                "parsed={parsed}"
            );
            assert!(
                parsed[key]["provider_failure_signature"]
                    .as_str()
                    .is_some_and(|signature| !signature.is_empty()),
                "parsed={parsed}"
            );
            assert_eq!(parsed[key]["assistant_count"], 0, "parsed={parsed}");
            assert_eq!(parsed[key]["user_count"], 1, "parsed={parsed}");
            assert_eq!(
                parsed[key]["loaded_large_image_count"], 0,
                "parsed={parsed}"
            );
            assert_eq!(
                parsed[key]["generation_control_visible"], false,
                "parsed={parsed}"
            );
            assert_eq!(
                parsed[key]["artifact_ids"].as_array().map(Vec::len),
                Some(0),
                "parsed={parsed}"
            );
        }
        for key in [
            "injection",
            "normal",
            "in_progress",
            "loaded_image",
            "transition",
        ] {
            assert_eq!(
                parsed[key]["provider_failure_visible"], false,
                "parsed={parsed}"
            );
        }

        let failure_probe: ResponseDomProbe = serde_json::from_value(parsed["failure_zh"].clone())
            .expect("deserialize turn-level image failure probe");
        let mut tracker = ResponseCompletionTracker::new_for_provider(
            Provider::ChatGpt,
            ExpectedOutputType::Image,
            0,
            0,
        );
        assert_eq!(
            tracker.observe(failure_probe.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(failure_probe.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            tracker.observe(failure_probe),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ProviderRejected)
        );
    }

    #[test]
    fn backend_polling_suppresses_active_image_generation_and_backs_off_on_http_429() {
        assert_eq!(BACKEND_RESPONSE_POLL_TICKS, 4);
        assert_eq!(BACKEND_IMAGE_RESPONSE_POLL_TICKS, 20);
        assert_eq!(BACKEND_IMAGE_TEXT_ONLY_REQUIRED_POLLS, 3);
        assert!(should_poll_backend_for_image(
            false,
            0,
            "conversation:conv-image"
        ));
        assert!(!should_poll_backend_for_image(
            true,
            0,
            "conversation:conv-image"
        ));
        assert!(!should_poll_backend_for_image(
            false,
            1,
            "conversation:conv-image"
        ));
        assert!(!should_poll_backend_for_image(false, 0, "home:chatgpt.com"));

        assert!(is_backend_rate_limited_reason("conversation_http_429"));
        assert!(is_backend_rate_limited_reason("session_http_429"));
        for reason in ["conversation_http_404", "session_http_500", ""] {
            assert!(!is_backend_rate_limited_reason(reason));
        }
        assert_eq!(next_backend_429_backoff(1), Duration::from_secs(30));
        assert_eq!(next_backend_429_backoff(2), Duration::from_secs(60));
        assert_eq!(next_backend_429_backoff(3), Duration::from_secs(120));
        assert_eq!(next_backend_429_backoff(4), Duration::from_secs(120));
    }

    /// Shipped source of one top-level function, resolved by bare name and a
    /// leading newline so no string literal inside this test module can shadow
    /// the real definition.  The response baseline and the image download
    /// execute their scripts through MCP and have no in-process builder, so
    /// their contracts are asserted against the shipped source instead of a
    /// runtime string.
    fn shipped_function_source(function_name: &str) -> &'static str {
        let source = include_str!("main.rs");
        let signature = format!("\nfn {function_name}(");
        let start = source
            .find(&signature)
            .unwrap_or_else(|| panic!("fn {function_name} must exist in src/main.rs"));
        let rest = &source[start + signature.len()..];
        let end = rest
            .find("\nfn ")
            .map(|offset| start + signature.len() + offset)
            .unwrap_or(source.len());
        &source[start + 1..end]
    }

    #[test]
    fn canonical_turn_grouping_is_injected_into_every_response_script() {
        // Shared helper contract: message nodes are grouped by their logical
        // turn scope before any count or content decision (2026-10 ChatGPT
        // renders the image gallery as a sibling of the keyed assistant unit).
        assert!(CANONICAL_TURN_GROUP_JS.contains("const turnGroups = (selector) => {"));
        assert!(CANONICAL_TURN_GROUP_JS.contains("[data-turn-key]"));
        assert!(CANONICAL_TURN_GROUP_JS.contains("[data-content-search-turn-key]"));
        assert!(CANONICAL_TURN_GROUP_JS.contains("[data-turn-id]"));
        assert!(TURN_IDENTITY_JS.contains("const turnIdentity = (group) => {"));

        // The probe script is built in-process, so the injected helpers and
        // logical-turn counts must be visible in the produced string.
        let probe_baseline = ResponseBaseline {
            initial_user_count: 2,
            initial_assistant_count: 3,
            ownership_token: "00000000-0000-4000-8000-000000000004".to_string(),
        };
        let probe = build_response_probe_script(Provider::ChatGpt, &probe_baseline).unwrap();
        assert!(probe.contains("const turnGroups = (selector) => {"));
        assert!(probe.contains("const turnIdentity = (group) => {"));
        assert!(probe.contains("[data-turn-key]"));
        assert!(probe.contains("[data-content-search-turn-key]"));
        assert!(probe.contains("turnGroups(assistantSelector)"));
        assert!(probe.contains("turnGroups(userSelector)"));
        assert!(probe.contains("turnIdentity(latestGroup)"));
        assert!(probe.contains("assistant_count: assistantGroups.length"));
        assert!(probe.contains("user_count: userGroups.length"));
        // Regression guard: raw node counting produced the 2026-10
        // assistant_count_changed fail-closed loop and must never return.
        assert!(!probe.contains("const messages = Array.from(document.querySelectorAll"));
        assert!(!probe.contains("document.querySelectorAll(assistantSelector)"));
        assert!(!probe.contains("document.querySelectorAll(userSelector)"));
        assert!(!probe.contains("semanticIdentity"));

        // Baseline and download must inject the same shared constants.
        let baseline = shipped_function_source("establish_response_baseline");
        assert!(
            baseline.contains(".replace(\"__CANONICAL_TURN_GROUP_JS__\", CANONICAL_TURN_GROUP_JS)")
        );
        assert!(baseline.contains("turnGroups(__USER_SELECTOR__).length"));
        assert!(baseline.contains("turnGroups(__ASSISTANT_SELECTOR__).length"));
        assert!(!baseline.contains("document.querySelectorAll(__ASSISTANT_SELECTOR__)"));
        assert!(!baseline.contains("const turnGroups"));

        let download = shipped_function_source("download_images_from_latest_message");
        assert!(
            download.contains(".replace(\"__CANONICAL_TURN_GROUP_JS__\", CANONICAL_TURN_GROUP_JS)")
        );
        assert!(download.contains(".replace(\"__TURN_IDENTITY_JS__\", TURN_IDENTITY_JS)"));
        assert!(
            download.contains("turnGroups(expectedIdentity ? assistantSelector : latestSelector)")
        );
        assert!(download.contains("turnIdentity(latestGroup)"));
        assert!(download.contains("const contentNodes = latestGroup ? latestGroup.nodes : [];"));
        assert!(download.contains("for (const node of contentNodes)"));
        assert!(!download.contains("const turnGroups"));
        assert!(!download.contains("semanticIdentity"));
        assert!(!download.contains("assistantMessages"));
    }

    #[test]
    fn chatgpt_response_selectors_cover_current_and_legacy_transcripts() {
        let assistant = Provider::ChatGpt.assistant_selector();
        let user = Provider::ChatGpt.user_selector();

        assert!(assistant.contains("[data-chatgpt-search-unit-key$=\":assistant\"]"));
        assert!(assistant.contains(".agent-turn"));
        assert!(assistant.contains("[data-message-author-role=\"assistant\"]"));
        assert!(user.contains("[data-chatgpt-search-unit-key$=\":user\"]"));
        assert!(user.contains("[data-message-author-role=\"user\"]"));
        assert_eq!(Provider::ChatGpt.latest_response_selector(), assistant);
    }

    #[test]
    fn chatgpt_provider_selectors_prefer_the_current_composer_and_submit_form() {
        let composers = Provider::ChatGpt.composer_selectors_json();
        let current = r#"[data-composer-markdown][contenteditable=\"true\"]"#;
        let legacy = r#"#prompt-textarea"#;
        assert!(composers.contains(current));
        assert!(composers.contains(legacy));
        assert!(
            composers.find(current) < composers.find(legacy),
            "the current ProseMirror composer must be tried before the legacy textarea"
        );

        let sends = Provider::ChatGpt.send_button_selectors_json();
        let current_submit = r#"form[data-chatgpt-composer] button[type=\"submit\"]"#;
        assert!(sends.contains(current_submit));
        assert!(sends.contains(r#"#composer-submit-button"#));
        assert!(
            sends.find(current_submit) < sends.find(r#"#composer-submit-button"#),
            "the current form submit button must be tried before legacy ids"
        );
    }

    #[test]
    fn chatgpt_ready_check_accepts_the_current_composer_and_login_surfaces() {
        let script = Provider::ChatGpt.ready_check_js();

        assert!(script.contains(r#"[data-composer-markdown][contenteditable="true"]"#));
        assert!(script.contains(r#"[data-testid="login-form"]"#));
        assert!(script.contains(r#"/(auth|login|signup)(\/|$)/i"#));
        assert!(script.contains("getClientRects"));
        assert!(script.contains("hasAuthButton"));
    }

    #[test]
    fn chatgpt_submission_verifies_prompt_before_and_after_send() {
        let prompt = format!(
            "workflow prompt begins\n{}\nsource.sha256: {}\nworkflow prompt ends",
            "required slide instructions ".repeat(40),
            "a".repeat(64)
        );
        let script = build_chatgpt_prompt_submission_script(&prompt).unwrap();
        let input_helper = include_str!("chatgpt_prompt_input.js");

        assert!(script.contains("workflow prompt begins"));
        assert!(script.contains("normalize(readText(composer)).includes(expectedText)"));
        assert!(script.contains("verifyPromptEcho(prompt, latestText)"));
        assert!(script.contains("semantic_projection_v2"));
        assert!(script.contains("anchor_matches"));
        assert!(script.contains("attempt < 900"));
        assert!(script.contains("let submitClicked = false"));
        assert!(script.contains("safe: ChatGPT send button did not become active"));
        assert!(script.contains("unknown: ChatGPT did not render the submitted prompt"));
        assert!(!script.contains("normalize(latestText).includes(expectedText)"));
        assert!(script.contains("initialUserCount + 1"));
        assert!(script.contains("verification: 'semantic_projection_v2'"));
        assert!(script.contains("verification: 'backend_conversation_v1'"));
        assert!(script.contains("provider_rejected: ChatGPT rejected"));
        assert!(script.contains("providerFailureVisible"));
        assert!(script.contains("你提交的訊息太長"));
        assert!(script.contains("verifyBackendPromptEcho"));
        assert!(script.contains("data.current_node"));
        assert!(script.contains("baseline_message"));
        assert!(script.contains("data-chatgpt-search-unit-key"));
        assert!(script.contains(r#"[data-composer-markdown][contenteditable=\"true\"]"#));
        assert!(script.contains(r#"form[data-chatgpt-composer] button[type=\"submit\"]"#));
        assert!(script.contains("isStopButton"));
        assert!(script.contains(
            ".find((element) => isVisibleAndEnabled(element) && !isStopButton(element))"
        ));
        assert!(!script.contains("__PROMPT__"));
        assert!(!script.contains("__PROMPT_ECHO_VERIFIER__"));
        assert!(!script.contains("__USER_SELECTOR__"));
        assert!(!script.contains("__SEND_SELECTORS__"));
        assert!(!script.contains("execCommand('insertText'"));
        assert!(input_helper.contains("'Input.insertText'"));
        assert!(input_helper.contains("--replace-existing"));
        assert!(input_helper.contains("composer-not-empty"));
        assert!(input_helper.contains("prompt insertion verification failed"));
        assert!(input_helper.contains("selectNodeContents(composer)"));
        assert!(input_helper.contains("process.stdin"));
        assert!(input_helper.contains("__ask_bridge_prompt_input_token"));
    }

    #[test]
    fn gemini_image_mode_recheck_is_inline_before_send_click_and_optional() {
        let baseline = AttachmentBaseline::default();
        let image_script =
            build_gemini_prompt_submission_script("make an image", &baseline, &[], 0, true)
                .unwrap();
        let image_check = image_script
            .find("verifyImageToolSelected(preClickOwned.root)")
            .expect("image requests must re-read the tool in the click task");
        let click = image_script
            .find("button.click();")
            .expect("submission script must click the owned send button");
        assert!(image_check < click);
        assert!(image_script.contains("if (requireImageTool)"));
        assert!(image_script.contains("safe: Gemini image tool pre-click verification failed"));

        let text_script =
            build_gemini_prompt_submission_script("summarize the image", &baseline, &[], 0, false)
                .unwrap();
        assert!(text_script.contains("const requireImageTool = false;"));
        assert!(text_script.contains("if (requireImageTool)"));
    }

    #[test]
    fn gemini_submit_vm_blocks_image_when_chip_disappears_but_text_reaches_send_button() {
        let baseline = AttachmentBaseline::default();
        let harness = r#"
const vm = require('node:vm');
const { script, requireImageTool } = JSON.parse(process.argv[1]);
let clicks = 0;
const box = { width: 10, height: 10 };
const button = {
  disabled: false,
  getAttribute(name) { return name === 'aria-disabled' ? 'false' : ''; },
  getBoundingClientRect() { return box; },
  matches() { return false; },
  click() { clicks += 1; throw new Error('test-send-sentinel'); },
};
const root = {
  querySelectorAll() { return []; },
  querySelector() { return button; },
  contains(node) { return node === button; },
  matches(selector) { return selector === 'input-area-v2'; },
};
const composer = {
  value: 'vm test prompt',
  innerText: 'vm test prompt',
  textContent: 'vm test prompt',
  getAttribute(name) { return name === 'aria-disabled' ? 'false' : ''; },
  getBoundingClientRect() { return box; },
  closest(selector) { return selector === 'input-area-v2' ? root : null; },
};
const document = {
  body: {},
  documentElement: {},
  querySelector() { return composer; },
  querySelectorAll(selector) {
    if (selector === 'user-query' || selector === '[role="alert"]') return [];
    if (selector === 'input-area-v2') return [root];
    return [];
  },
};
const window = {
  location: { origin: 'https://gemini.google.com' },
  getComputedStyle() { return { display: 'block', visibility: 'visible', opacity: '1' }; },
};
const context = { window, document, URL, setTimeout, clearTimeout, console };
(async () => {
  const run = vm.runInNewContext(script, context);
  run();
  for (let i = 0; i < 100 && (!window.__submit_status || window.__submit_status === 'pending'); i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 1));
  }
  console.log(JSON.stringify({ status: window.__submit_status, clicks, requireImageTool }));
})();
"#;

        let run_case = |require_image_tool: bool| {
            let script = build_gemini_prompt_submission_script(
                "vm test prompt",
                &baseline,
                &[],
                0,
                require_image_tool,
            )
            .unwrap();
            let input = serde_json::json!({
                "script": script,
                "requireImageTool": require_image_tool,
            })
            .to_string();
            let output = Command::new("node")
                .arg("-e")
                .arg(harness)
                .arg(input)
                .output()
                .expect("node vm harness should run");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };

        let image_result = run_case(true);
        assert_eq!(image_result["requireImageTool"], true);
        assert_eq!(image_result["clicks"], 0);
        assert!(
            image_result["status"]
                .as_str()
                .unwrap()
                .contains("safe: Gemini image tool pre-click verification failed")
        );

        let text_result = run_case(false);
        assert_eq!(text_result["requireImageTool"], false);
        assert_eq!(text_result["clicks"], 1);
        assert!(
            text_result["status"]
                .as_str()
                .unwrap()
                .contains("safe: Gemini submission verification failed")
        );
    }

    #[test]
    fn chatgpt_chat_mode_contract_switches_only_through_a_bounded_toggle() {
        let script = chatgpt_chat_mode_script();

        assert!(script.contains("form[data-chatgpt-composer]"));
        assert!(script.contains(":scope > button[aria-pressed]"));
        assert!(script.contains("attempt < 40"));
        assert!(script.contains("status: 'chat'"));
        assert!(script.contains("status: 'switched'"));
        assert!(script.contains("status: 'unavailable'"));
        assert!(script.contains("status: 'failed'"));
    }

    #[test]
    fn legacy_schema_v2_receipt_defaults_new_response_fields() {
        let root = make_test_dir("legacy_response_receipt");
        let path = root.join("receipt.json");
        let legacy = serde_json::json!({
            "schema_version": 2,
            "capability": ISOLATED_NEW_TAB_CAPABILITY,
            "capabilities": [ISOLATED_NEW_TAB_CAPABILITY, VERIFIED_FILE_UPLOAD_CAPABILITY],
            "attachment_verification": "verified",
            "attachment_count": 1,
            "attachment_total_bytes": 123,
            "prompt_submission": "submitted",
            "failure_code": null
        });
        write_private_json(&path, &legacy).unwrap();
        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(receipt.expected_output_type, ExpectedOutputType::Text);
        assert_eq!(receipt.response_completion, ResponseCompletion::Pending);
        assert_eq!(receipt.downloaded_image_count, 0);
        assert_eq!(receipt.response_failure_code, None);
        assert_eq!(receipt.model_selection, ModelSelection::NotRequested);
        assert_eq!(receipt.model_selection_contract, None);
        assert_eq!(receipt.model_selection_evidence, None);
        assert_eq!(receipt.failure_stage, None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn model_selection_receipt_records_verified_and_failed_states() {
        let verified_root = make_test_dir("model_selection_verified");
        let verified_path = verified_root.join("receipt.json");
        write_private_json(&verified_path, &SessionReceipt::new(0, 0)).unwrap();
        record_model_selection_verified(
            &verified_path,
            ModelSelectionOutcome {
                contract: ModelSelectionContract::ReasoningCalibratedControlV2,
                evidence: ModelSelectionEvidence::ClosedSetCalibrationV1,
                direct_semantic_count: None,
                position_count: None,
            },
        )
        .unwrap();
        let verified = read_session_receipt(&verified_path).unwrap();
        assert_eq!(verified.model_selection, ModelSelection::Verified);
        assert_eq!(
            verified.model_selection_contract,
            Some(ModelSelectionContract::ReasoningCalibratedControlV2)
        );
        assert_eq!(
            verified.model_selection_evidence,
            Some(ModelSelectionEvidence::ClosedSetCalibrationV1)
        );
        assert_eq!(verified.failure_stage, None);
        assert_eq!(verified.failure_code, None);

        let failed_root = make_test_dir("model_selection_failed");
        let failed_path = failed_root.join("receipt.json");
        write_private_json(&failed_path, &SessionReceipt::new(0, 0)).unwrap();
        record_model_selection_failed(&failed_path).unwrap();
        let failed = read_session_receipt(&failed_path).unwrap();
        assert_eq!(failed.model_selection, ModelSelection::Failed);
        assert_eq!(failed.model_selection_contract, None);
        assert_eq!(failed.model_selection_evidence, None);
        assert_eq!(
            failed.failure_stage.as_deref(),
            Some(MODEL_SELECTION_FAILURE_STAGE)
        );
        assert_eq!(
            failed.failure_code.as_deref(),
            Some(MODEL_SELECTION_FAILURE_CODE)
        );
        assert_eq!(failed.prompt_submission, PromptSubmission::NotStarted);

        std::fs::remove_dir_all(verified_root).unwrap();
        std::fs::remove_dir_all(failed_root).unwrap();
    }

    #[test]
    fn chatgpt_model_selection_scripts_declare_both_contracts_without_dom_payloads() {
        let source = include_str!("main.rs");
        let target_json = serde_json::to_string("即時").unwrap();
        let selection_script = build_chatgpt_model_selection_script(&target_json);
        assert!(selection_script.contains("data-model-reasoning-effort-slider"));
        assert!(selection_script.contains("[data-reasoning-slider]"));
        assert!(selection_script.contains("aria-valuemin"));
        assert!(selection_script.contains("model radio selection was not verified"));
        assert!(selection_script.contains("legacy_menu_v1"));
        assert!(selection_script.contains("slider_ready"));
        assert!(selection_script.contains("state_owner_relation"));
        assert!(selection_script.contains("focus_owner_relation"));
        assert!(selection_script.contains("role_evidence"));
        assert!(selection_script.contains("state owner is ambiguous"));
        assert!(selection_script.contains("focus owner is ambiguous"));
        assert!(selection_script.contains("aria-labelledby"));
        assert!(selection_script.contains("ordinal_conflict"));
        assert!(selection_script.contains("semantic_effort"));
        assert!(selection_script.contains("document.activeElement === focusOwner"));
        assert!(!selection_script.contains("outerHTML"));
        assert!(!selection_script.contains("__CONTROL_BUNDLE_RESOLVER__"));
        assert!(source.contains("include_str!(\"chatgpt_control_bundle_resolver.js\")"));
        assert!(source.contains("previous.now - 1"));
        assert!(source.contains("previous.now + 1"));
        assert!(source.contains("reasoning slider reopen status"));

        let state_script = build_chatgpt_slider_state_script(&target_json);
        assert!(state_script.contains("aria-describedby"));
        assert!(state_script.contains("aria-valuenow"));
        assert!(state_script.contains("announcement_present"));
        assert!(state_script.contains("state_owner_relation"));
        assert!(state_script.contains("semantic_effort"));
        assert!(!state_script.contains("__PROMPT__"));

        let reopen_script = build_chatgpt_reopen_slider_script();
        assert!(reopen_script.contains("state_owner_relation"));
        assert!(!reopen_script.contains("__CONTROL_BUNDLE_RESOLVER__"));
    }

    #[test]
    fn reasoning_effort_aliases_use_the_exact_three_position_mapping() {
        assert_eq!(
            ReasoningEffort::from_label("即時"),
            Some(ReasoningEffort::Instant)
        );
        assert_eq!(
            ReasoningEffort::from_label("selected fast"),
            Some(ReasoningEffort::Instant)
        );
        assert_eq!(
            ReasoningEffort::from_label("中等推理"),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(
            ReasoningEffort::from_label("HIGH"),
            Some(ReasoningEffort::High)
        );
    }

    #[test]
    fn ordered_domain_state_requires_consistent_span_ordinal_and_labels() {
        let valid = serde_json::json!({
            "found": true,
            "marker_present": true,
            "marker_count": 1,
            "role_slider": true,
            "role_evidence": "slider",
            "state_owner_relation": "marker",
            "focus_owner_relation": "state_owner",
            "min": 0,
            "max": 2,
            "now": 0,
            "matched": false,
            "announcement_present": true,
            "ordinal_present": true,
            "ordinal_current": 1,
            "ordinal_total": 3,
            "ordinal_consistent": true,
            "semantic_effort": null,
            "semantic_conflict": false,
            "focused": true
        });
        let state = parse_chatgpt_slider_state(&valid).unwrap();
        state.validate_ordered_domain().unwrap();
        assert!(state.requires_bounded_ordinal());

        let mut marked_without_ordinal = valid.clone();
        marked_without_ordinal["ordinal_present"] = serde_json::json!(false);
        marked_without_ordinal["ordinal_current"] = serde_json::Value::Null;
        marked_without_ordinal["ordinal_total"] = serde_json::Value::Null;
        marked_without_ordinal["announcement_present"] = serde_json::json!(false);
        let marked_without_ordinal = parse_chatgpt_slider_state(&marked_without_ordinal).unwrap();
        assert!(marked_without_ordinal.requires_bounded_ordinal());
        marked_without_ordinal.validate_ordered_domain().unwrap();
        ChatGptLabeledPositionLedger::default()
            .observe(&marked_without_ordinal)
            .unwrap();

        let mut direct_semantic = valid.clone();
        direct_semantic["semantic_effort"] = serde_json::json!("high");
        parse_chatgpt_slider_state(&direct_semantic)
            .unwrap()
            .validate_ordered_domain()
            .unwrap();

        let mut semantic_conflict = valid.clone();
        semantic_conflict["semantic_conflict"] = serde_json::json!(true);
        assert!(
            parse_chatgpt_slider_state(&semantic_conflict)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut ordinal_mismatch = valid.clone();
        ordinal_mismatch["ordinal_current"] = serde_json::json!(2);
        assert!(
            parse_chatgpt_slider_state(&ordinal_mismatch)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut focus_failure = valid.clone();
        focus_failure["focused"] = serde_json::json!(false);
        assert!(parse_chatgpt_slider_state(&focus_failure).is_err());

        // An ordinal that disagrees with the announced span still fails,
        // even when the value itself is legal.
        let mut unknown_cardinality = valid.clone();
        unknown_cardinality["ordinal_total"] = serde_json::json!(4);
        assert!(
            parse_chatgpt_slider_state(&unknown_cardinality)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        // A four-position page with a matching ordinal is a legal labeled
        // domain (the former hard-coded three-state profile is gone).
        let mut four_position = valid.clone();
        four_position["max"] = serde_json::json!(3);
        four_position["now"] = serde_json::json!(2);
        four_position["ordinal_current"] = serde_json::json!(3);
        four_position["ordinal_total"] = serde_json::json!(4);
        four_position["semantic_effort"] = serde_json::json!("high");
        four_position["tick_count"] = serde_json::json!(4);
        four_position["lock_map_present"] = serde_json::json!(true);
        four_position["locked_positions"] = serde_json::json!([3]);
        four_position["current_locked"] = serde_json::json!(false);
        let four_position = parse_chatgpt_slider_state(&four_position).unwrap();
        four_position.validate_ordered_domain().unwrap();
        assert_eq!(four_position.span(), 4);

        // The same page whose ordinal claims three positions fails closed.
        let mut three_position_ordinal = valid;
        three_position_ordinal["ordinal_current"] = serde_json::json!(2);
        assert!(
            parse_chatgpt_slider_state(&three_position_ordinal)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );
    }

    #[test]
    fn resolved_bounded_ordinal_accepts_roleless_and_split_owner_profiles() {
        let roleless = serde_json::json!({
            "found": true,
            "marker_present": true,
            "marker_count": 1,
            "role_evidence": "missing",
            "state_owner_relation": "marker",
            "focus_owner_relation": "state_owner",
            "min": 0,
            "max": 2,
            "now": 0,
            "matched": false,
            "announcement_present": true,
            "ordinal_present": true,
            "ordinal_current": 1,
            "ordinal_total": 3,
            "ordinal_consistent": true,
            "semantic_effort": null,
            "semantic_conflict": false,
            "focused": true
        });
        let roleless_state = parse_chatgpt_slider_state(&roleless).unwrap();
        roleless_state.validate_ordered_domain().unwrap();

        let mut split_owner = roleless.clone();
        split_owner["state_owner_relation"] = serde_json::json!("descendant");
        split_owner["role_evidence"] = serde_json::json!("native_range");
        let split_state = parse_chatgpt_slider_state(&split_owner).unwrap();
        split_state.validate_ordered_domain().unwrap();
        assert!(!roleless_state.same_observable_state(&split_state));

        let mut exact_role = roleless.clone();
        exact_role["role_evidence"] = serde_json::json!("slider");
        let exact_state = parse_chatgpt_slider_state(&exact_role).unwrap();
        exact_state.validate_ordered_domain().unwrap();

        let mut conflicting_role = roleless.clone();
        conflicting_role["role_evidence"] = serde_json::json!("conflict");
        assert!(
            parse_chatgpt_slider_state(&conflicting_role)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut ambiguous_marker = roleless.clone();
        ambiguous_marker["marker_count"] = serde_json::json!(2);
        assert!(
            parse_chatgpt_slider_state(&ambiguous_marker)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut invalid_relation = roleless;
        invalid_relation["state_owner_relation"] = serde_json::json!("ancestor");
        assert!(parse_chatgpt_slider_state(&invalid_relation).is_err());
    }

    #[test]
    fn labeled_position_ledger_counts_only_the_accepted_window_and_rejects_contradictions() {
        let base = serde_json::json!({
            "found": true,
            "marker_present": true,
            "marker_count": 1,
            "role_evidence": "missing",
            "state_owner_relation": "marker",
            "focus_owner_relation": "state_owner",
            "min": 0,
            "max": 3,
            "now": 0,
            "matched": false,
            "announcement_present": false,
            "ordinal_present": false,
            "ordinal_current": null,
            "ordinal_total": null,
            "ordinal_consistent": false,
            "ordinal_conflict": false,
            "semantic_effort": null,
            "semantic_conflict": false,
            "focused": true
        });
        let state_for = |min: i64, max: i64, now: i64, effort: Option<&str>| {
            let mut value = base.clone();
            value["min"] = serde_json::json!(min);
            value["max"] = serde_json::json!(max);
            value["now"] = serde_json::json!(now);
            value["semantic_effort"] =
                effort.map_or(serde_json::Value::Null, |effort| serde_json::json!(effort));
            parse_chatgpt_slider_state(&value).unwrap()
        };

        // Only reads taken in the exact accepted window are counted.
        let mut ledger = ChatGptLabeledPositionLedger::default();
        ledger
            .observe(&state_for(0, 3, 0, Some("instant")))
            .unwrap();
        ledger.observe(&state_for(0, 3, 1, Some("medium"))).unwrap();
        ledger.observe(&state_for(0, 3, 2, Some("high"))).unwrap();
        ledger.observe(&state_for(0, 3, 3, None)).unwrap();
        assert_eq!(ledger.window_count(0, 3), 3);
        assert_eq!(ledger.window_count(0, 2), 0);
        assert_eq!(ledger.window_count(1, 3), 0);

        // A re-rendered window may observe the same tier again without
        // inflating the accepted window's count (F2).
        let mut rerendered = ledger.clone();
        rerendered
            .observe(&state_for(1, 3, 2, Some("high")))
            .unwrap();
        assert_eq!(rerendered.window_count(0, 3), 3);
        assert_eq!(rerendered.window_count(1, 3), 1);

        // The same position may not change its label inside one window.
        let mut changed = ChatGptLabeledPositionLedger::default();
        changed
            .observe(&state_for(0, 3, 1, Some("medium")))
            .unwrap();
        assert!(changed.observe(&state_for(0, 3, 1, Some("high"))).is_err());

        // Two positions may not carry the same recognizable label.
        let mut duplicate = ChatGptLabeledPositionLedger::default();
        duplicate
            .observe(&state_for(0, 3, 1, Some("high")))
            .unwrap();
        assert!(
            duplicate
                .observe(&state_for(0, 3, 2, Some("high")))
                .is_err()
        );

        // Unrecognizable announcements are skipped, never counted.
        let mut unknown_only = ChatGptLabeledPositionLedger::default();
        unknown_only.observe(&state_for(0, 3, 3, None)).unwrap();
        assert_eq!(unknown_only.window_count(0, 3), 0);

        let mut semantic_conflict = base.clone();
        semantic_conflict["semantic_conflict"] = serde_json::json!(true);
        assert!(
            ChatGptLabeledPositionLedger::default()
                .observe(&parse_chatgpt_slider_state(&semantic_conflict).unwrap())
                .is_err()
        );
    }

    #[test]
    fn v5_receipt_carries_direct_semantic_count_only_for_v5_verified_selections() {
        let dir = make_test_dir("v5_receipt_count");
        let path = dir.join("receipt.json");
        write_private_json(&path, &SessionReceipt::new(0, 0)).unwrap();

        record_model_selection_verified(
            &path,
            ModelSelectionOutcome {
                contract: ModelSelectionContract::ReasoningOrderedControlV3,
                evidence: ModelSelectionEvidence::OrderedBoundedEffortV1,
                direct_semantic_count: Some(1),
                position_count: None,
            },
        )
        .unwrap();
        let v5 = read_session_receipt(&path).unwrap();
        assert_eq!(v5.model_selection_direct_semantic_count, Some(1));

        // Legacy (v1/v4) verified selection must never carry a v5 count.
        record_model_selection_verified(
            &path,
            ModelSelectionOutcome {
                contract: ModelSelectionContract::ReasoningCalibratedControlV2,
                evidence: ModelSelectionEvidence::ClosedSetCalibrationV1,
                direct_semantic_count: None,
                position_count: None,
            },
        )
        .unwrap();
        let v4 = read_session_receipt(&path).unwrap();
        assert_eq!(v4.model_selection_direct_semantic_count, None);
        assert_eq!(
            v4.model_selection_contract,
            Some(ModelSelectionContract::ReasoningCalibratedControlV2)
        );

        // Failed receipts clear contract/evidence/count entirely.
        record_model_selection_failed(&path).unwrap();
        let failed = read_session_receipt(&path).unwrap();
        assert_eq!(failed.model_selection_direct_semantic_count, None);
        assert_eq!(failed.model_selection_contract, None);
        assert_eq!(failed.model_selection_evidence, None);

        // A v5 verified outcome without a legal count is rejected.
        write_private_json(&path, &SessionReceipt::new(0, 0)).unwrap();
        assert!(
            record_model_selection_verified(
                &path,
                ModelSelectionOutcome {
                    contract: ModelSelectionContract::ReasoningOrderedControlV3,
                    evidence: ModelSelectionEvidence::OrderedBoundedEffortV1,
                    direct_semantic_count: None,
                    position_count: None,
                },
            )
            .is_err()
        );

        // A v5 verified outcome above 3 is rejected (unknown profile).
        write_private_json(&path, &SessionReceipt::new(0, 0)).unwrap();
        assert!(
            record_model_selection_verified(
                &path,
                ModelSelectionOutcome {
                    contract: ModelSelectionContract::ReasoningOrderedControlV3,
                    evidence: ModelSelectionEvidence::OrderedBoundedEffortV1,
                    direct_semantic_count: Some(4),
                    position_count: None,
                },
            )
            .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct FakeSliderPage {
        labels: Vec<Option<ReasoningEffort>>,
        locked: Vec<bool>,
        target: ReasoningEffort,
        min: i64,
        now: i64,
        announcement: bool,
        reads: usize,
        drop_last_after_reads: Option<usize>,
        shift_min_after_reads: Option<usize>,
        presses: Vec<String>,
        reopen_calls: usize,
    }

    impl FakeSliderPage {
        fn new(
            labels: Vec<Option<ReasoningEffort>>,
            locked: Vec<bool>,
            now: i64,
            target: ReasoningEffort,
        ) -> Self {
            assert_eq!(labels.len(), locked.len());
            Self {
                labels,
                locked,
                target,
                min: 0,
                now,
                announcement: true,
                reads: 0,
                drop_last_after_reads: None,
                shift_min_after_reads: None,
                presses: Vec::new(),
                reopen_calls: 0,
            }
        }

        fn span(&self) -> i64 {
            i64::try_from(self.labels.len()).unwrap_or(0)
        }

        fn max(&self) -> i64 {
            self.min + self.span() - 1
        }

        fn locked_positions(&self) -> Vec<i64> {
            self.locked
                .iter()
                .enumerate()
                .filter(|(_, locked)| **locked)
                .map(|(index, _)| self.min + i64::try_from(index).unwrap_or(0))
                .collect()
        }

        fn projection(&self) -> serde_json::Value {
            let index = usize::try_from(self.now - self.min).unwrap_or(0);
            let effort = self.labels.get(index).copied().flatten();
            let locked = self.locked.get(index).copied().unwrap_or(false);
            serde_json::json!({
                "found": true,
                "marker_present": true,
                "marker_count": 1,
                "role_evidence": "slider",
                "state_owner_relation": "marker",
                "focus_owner_relation": "state_owner",
                "min": self.min,
                "max": self.max(),
                "now": self.now,
                "matched": effort == Some(self.target),
                "announcement_present": self.announcement,
                "ordinal_present": self.announcement,
                "ordinal_current": self.now - self.min + 1,
                "ordinal_total": self.span(),
                "ordinal_consistent": true,
                "ordinal_conflict": false,
                "semantic_effort": effort.map(|effort| match effort {
                    ReasoningEffort::Instant => "instant",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                }),
                "semantic_conflict": false,
                "semantic_unknown": self.announcement && effort.is_none(),
                "focused": true,
                "tick_count": self.span(),
                "lock_map_present": true,
                "locked_positions": self.locked_positions(),
                "current_locked": locked,
            })
        }

        fn state(&self) -> ChatGptSliderState {
            parse_chatgpt_slider_state(&self.projection()).unwrap()
        }
    }

    impl ChatGptSliderPage for FakeSliderPage {
        fn read_slider(&mut self) -> Result<ChatGptSliderState, String> {
            self.reads += 1;
            if let Some(threshold) = self.shift_min_after_reads
                && self.reads > threshold
            {
                self.min += 1;
                self.now += 1;
                self.shift_min_after_reads = None;
            }
            if let Some(threshold) = self.drop_last_after_reads
                && self.reads > threshold
                && self.span() > 2
            {
                self.labels.pop();
                self.locked.pop();
                self.drop_last_after_reads = None;
            }
            Ok(self.state())
        }

        fn press_key(&mut self, key: &str) -> Result<(), String> {
            self.presses.push(key.to_string());
            match key {
                "ArrowLeft" => self.now = (self.now - 1).max(self.min),
                "ArrowRight" => self.now = (self.now + 1).min(self.max()),
                "Escape" => {}
                other => return Err(format!("unexpected key {}", other)),
            }
            Ok(())
        }

        fn reopen_slider(&mut self) -> Result<(), String> {
            self.reopen_calls += 1;
            Ok(())
        }

        fn settle(&mut self) {}
    }

    #[test]
    fn labeled_walker_selects_the_target_label_on_a_four_position_page() {
        let mut page = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
                None,
            ],
            vec![false, false, false, true],
            2,
            ReasoningEffort::High,
        );
        let initial = page.state();
        let outcome =
            select_chatgpt_labeled_ordered_control(&mut page, ReasoningEffort::High, initial)
                .unwrap();
        assert_eq!(
            outcome.contract,
            ModelSelectionContract::ReasoningLabeledOrderedControlV4
        );
        assert_eq!(
            outcome.evidence,
            ModelSelectionEvidence::LabeledEffortPositionMapV1
        );
        assert_eq!(outcome.position_count, Some(4));
        assert_eq!(outcome.direct_semantic_count, Some(3));
        assert_eq!(page.now, 2);
        assert_eq!(page.reopen_calls, 1);
        assert_eq!(
            page.presses
                .iter()
                .filter(|key| key.as_str() == "Escape")
                .count(),
            2
        );
    }

    #[test]
    fn labeled_walker_accepts_a_locked_start_and_a_minimum_target() {
        let mut page = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
                None,
            ],
            vec![false, false, false, true],
            3,
            ReasoningEffort::Instant,
        );
        let initial = page.state();
        assert!(initial.current_locked);
        let outcome =
            select_chatgpt_labeled_ordered_control(&mut page, ReasoningEffort::Instant, initial)
                .unwrap();
        assert_eq!(page.now, 0);
        assert_eq!(outcome.position_count, Some(4));
        assert_eq!(outcome.direct_semantic_count, Some(3));
    }

    #[test]
    fn labeled_walker_refuses_locked_barriers_duplicate_labels_and_missing_announcements() {
        let mut barrier = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                None,
            ],
            vec![false, false, true],
            2,
            ReasoningEffort::High,
        );
        let initial = barrier.state();
        let error =
            select_chatgpt_labeled_ordered_control(&mut barrier, ReasoningEffort::High, initial)
                .unwrap_err();
        assert!(error.contains("unlocked slider domain"), "{}", error);

        let mut duplicate = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::High),
                Some(ReasoningEffort::High),
            ],
            vec![false, false, false],
            2,
            ReasoningEffort::High,
        );
        let initial = duplicate.state();
        let error =
            select_chatgpt_labeled_ordered_control(&mut duplicate, ReasoningEffort::High, initial)
                .unwrap_err();
        assert!(
            error.contains("duplicate semantic labels")
                || error.contains("semantic calibration conflict"),
            "{}",
            error
        );

        let mut silent = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
            ],
            vec![false, false, false],
            2,
            ReasoningEffort::High,
        );
        silent.announcement = false;
        let initial = silent.state();
        let error =
            select_chatgpt_labeled_ordered_control(&mut silent, ReasoningEffort::High, initial)
                .unwrap_err();
        assert!(error.contains("announcement was not verified"), "{}", error);
    }

    #[test]
    fn labeled_walker_survives_domain_rerender_without_losing_the_selection() {
        // The trailing locked tier disappears mid-run (F2: 4 -> 3 positions).
        let mut shrinking = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
                None,
            ],
            vec![false, false, false, true],
            2,
            ReasoningEffort::High,
        );
        shrinking.drop_last_after_reads = Some(3);
        let initial = shrinking.state();
        let outcome =
            select_chatgpt_labeled_ordered_control(&mut shrinking, ReasoningEffort::High, initial)
                .unwrap();
        assert_eq!(outcome.position_count, Some(3));
        assert_eq!(outcome.direct_semantic_count, Some(3));

        // The whole window shifts by one position before the walk starts
        // (min 0 -> 1). The legal selection must survive and the receipt
        // count must stay inside the accepted window.
        let mut shifting = FakeSliderPage::new(
            vec![
                Some(ReasoningEffort::Instant),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
                None,
            ],
            vec![false, false, false, true],
            2,
            ReasoningEffort::High,
        );
        shifting.shift_min_after_reads = Some(0);
        let shifted = shifting.read_slider().unwrap();
        assert_eq!(shifted.min, 1);
        assert_eq!(shifted.now, 3);
        let outcome =
            select_chatgpt_labeled_ordered_control(&mut shifting, ReasoningEffort::High, shifted)
                .unwrap();
        assert_eq!(outcome.position_count, Some(4));
        let position_count = outcome.position_count.unwrap();
        let count = outcome.direct_semantic_count.unwrap();
        assert!(count >= 1 && count <= position_count, "{}", count);
    }

    #[test]
    fn ordered_domain_accepts_wide_labeled_profiles_and_rejects_lock_or_span_drift() {
        let base = serde_json::json!({
            "found": true,
            "marker_present": true,
            "marker_count": 1,
            "role_evidence": "slider",
            "state_owner_relation": "marker",
            "focus_owner_relation": "state_owner",
            "min": 0,
            "max": 3,
            "now": 2,
            "matched": true,
            "announcement_present": true,
            "ordinal_present": true,
            "ordinal_current": 3,
            "ordinal_total": 4,
            "ordinal_consistent": true,
            "ordinal_conflict": false,
            "semantic_effort": "high",
            "semantic_conflict": false,
            "focused": true,
            "tick_count": 4,
            "lock_map_present": true,
            "locked_positions": [3],
            "current_locked": false,
            "semantic_unknown": false
        });
        let four = parse_chatgpt_slider_state(&base).unwrap();
        four.validate_ordered_domain().unwrap();
        assert_eq!(four.span(), 4);

        // A locked start is legal evidence as long as the map agrees (F-05).
        let mut locked_start = base.clone();
        locked_start["now"] = serde_json::json!(3);
        locked_start["ordinal_current"] = serde_json::json!(4);
        locked_start["semantic_effort"] = serde_json::Value::Null;
        locked_start["semantic_unknown"] = serde_json::json!(true);
        locked_start["current_locked"] = serde_json::json!(true);
        parse_chatgpt_slider_state(&locked_start)
            .unwrap()
            .validate_ordered_domain()
            .unwrap();

        // Root-only lock evidence (no ticks) must not fail the whole domain.
        let mut root_only = base.clone();
        root_only["lock_map_present"] = serde_json::json!(false);
        root_only["tick_count"] = serde_json::Value::Null;
        root_only["locked_positions"] = serde_json::Value::Null;
        root_only["current_locked"] = serde_json::json!(false);
        parse_chatgpt_slider_state(&root_only)
            .unwrap()
            .validate_ordered_domain()
            .unwrap();

        // Spans outside 2..=8 fail closed at parse time.
        let mut too_small = base.clone();
        too_small["max"] = serde_json::json!(0);
        too_small["now"] = serde_json::json!(0);
        assert!(parse_chatgpt_slider_state(&too_small).is_err());

        let mut too_large = base.clone();
        too_large["max"] = serde_json::json!(8);
        assert!(parse_chatgpt_slider_state(&too_large).is_err());

        // A short lock map, an out-of-range lock and a lock verdict that
        // contradicts the map all fail closed.
        let mut short_map = base.clone();
        short_map["tick_count"] = serde_json::json!(2);
        assert!(
            parse_chatgpt_slider_state(&short_map)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut out_of_range = base.clone();
        out_of_range["locked_positions"] = serde_json::json!([5]);
        assert!(
            parse_chatgpt_slider_state(&out_of_range)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        let mut contradicting = base.clone();
        contradicting["current_locked"] = serde_json::json!(true);
        assert!(
            parse_chatgpt_slider_state(&contradicting)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );

        // The ordinal must match the announced span, never a fixed total.
        let mut bad_ordinal = base;
        bad_ordinal["ordinal_total"] = serde_json::json!(3);
        assert!(
            parse_chatgpt_slider_state(&bad_ordinal)
                .unwrap()
                .validate_ordered_domain()
                .is_err()
        );
    }

    #[test]
    fn v6_receipt_requires_position_and_direct_semantic_counts_inside_the_hit_window() {
        let dir = make_test_dir("v6_receipt_count");
        let path = dir.join("receipt.json");
        let fresh = || write_private_json(&path, &SessionReceipt::new(0, 0)).unwrap();
        let v6 =
            |position_count: Option<u8>, direct_semantic_count: Option<u8>| ModelSelectionOutcome {
                contract: ModelSelectionContract::ReasoningLabeledOrderedControlV4,
                evidence: ModelSelectionEvidence::LabeledEffortPositionMapV1,
                direct_semantic_count,
                position_count,
            };

        for (position_count, direct_semantic_count) in [(2u8, 1u8), (4, 1), (4, 4), (8, 1), (8, 8)]
        {
            fresh();
            record_model_selection_verified(
                &path,
                v6(Some(position_count), Some(direct_semantic_count)),
            )
            .unwrap();
            let receipt = read_session_receipt(&path).unwrap();
            assert_eq!(receipt.model_selection_position_count, Some(position_count));
            assert_eq!(
                receipt.model_selection_direct_semantic_count,
                Some(direct_semantic_count)
            );
            assert_eq!(
                receipt.model_selection_contract,
                Some(ModelSelectionContract::ReasoningLabeledOrderedControlV4)
            );
            assert_eq!(
                receipt.model_selection_evidence,
                Some(ModelSelectionEvidence::LabeledEffortPositionMapV1)
            );
        }

        for (position_count, direct_semantic_count) in [
            (None, Some(1u8)),
            (Some(4u8), None),
            (Some(1), Some(1)),
            (Some(9), Some(1)),
            (Some(4), Some(0)),
            (Some(4), Some(5)),
        ] {
            fresh();
            assert!(
                record_model_selection_verified(&path, v6(position_count, direct_semantic_count))
                    .is_err(),
                "{:?}",
                (position_count, direct_semantic_count)
            );
        }

        // Legacy contracts never carry the v6 position count.
        fresh();
        record_model_selection_verified(
            &path,
            ModelSelectionOutcome {
                contract: ModelSelectionContract::ReasoningOrderedControlV3,
                evidence: ModelSelectionEvidence::OrderedBoundedEffortV1,
                direct_semantic_count: Some(3),
                position_count: Some(4),
            },
        )
        .unwrap();
        let legacy = read_session_receipt(&path).unwrap();
        assert_eq!(legacy.model_selection_position_count, None);
        assert_eq!(legacy.model_selection_direct_semantic_count, Some(3));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capabilities_and_receipts_declare_v5_and_v6_everywhere() {
        let value = capabilities_value();
        let capabilities = value["capabilities"].as_array().unwrap();
        for capability in [
            VERIFIED_MODEL_SELECTION_V5_CAPABILITY,
            VERIFIED_MODEL_SELECTION_V6_CAPABILITY,
        ] {
            assert!(
                capabilities
                    .iter()
                    .any(|entry| entry.as_str() == Some(capability)),
                "{}",
                capability
            );
        }
        let v6 = &value["verified_model_selection_v6"];
        assert_eq!(v6["labeled_position_map"]["minimum_span"], 2);
        assert_eq!(v6["labeled_position_map"]["maximum_span"], 8);
        assert_eq!(
            v6["labeled_position_map"]["target_index_source"],
            "direct_label_match"
        );
        assert!(
            v6["selection_contracts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry.as_str() == Some("reasoning_labeled_ordered_control_v4"))
        );
        assert!(
            v6["receipt_fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry.as_str() == Some("model_selection_position_count"))
        );

        let receipt = SessionReceipt::new(0, 0);
        assert!(
            receipt
                .capabilities
                .iter()
                .any(|entry| entry == VERIFIED_MODEL_SELECTION_V6_CAPABILITY)
        );

        let source = include_str!("main.rs");
        assert!(source.contains("println!(\"  {}\", VERIFIED_MODEL_SELECTION_V5_CAPABILITY);"));
        assert!(source.contains("println!(\"  {}\", VERIFIED_MODEL_SELECTION_V6_CAPABILITY);"));
    }

    #[test]
    fn backend_response_probe_declares_capability_and_is_chatgpt_only() {
        let value = capabilities_value();
        assert!(
            value["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry.as_str() == Some(VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY))
        );
        assert_eq!(
            value[VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY]["finish_state"].as_str(),
            Some("finished_successfully")
        );
        assert_eq!(
            value[VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY]["identity_gate"].as_str(),
            Some(
                "linear-chain-user-delta-exactly-one-and-single-end-turn-answer-after-newest-prompt"
            )
        );
        assert_eq!(
            value[VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY]["assistant_node_policy"].as_str(),
            Some("count-only-end-turn-final-answers")
        );
        let receipt = SessionReceipt::new(0, 0);
        assert!(
            receipt
                .capabilities
                .iter()
                .any(|entry| entry == VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY)
        );
        let script = build_backend_response_probe_script(Provider::ChatGpt)
            .expect("chatgpt backend probe script");
        assert!(script.contains("/backend-api/conversation/"));
        assert!(script.contains("/api/auth/session"));
        // The probe may only count `end_turn` answers: one ChatGPT turn
        // expands into several assistant-role nodes, so raw assistant-role
        // counts would misread a single turn as an identity change.
        assert!(script.contains("message.end_turn === true"));
        assert!(script.contains("answers_after_last_user"));
        assert!(!script.contains("const assistants = messages.filter"));
        assert!(build_backend_response_probe_script(Provider::Gemini).is_err());
    }

    #[test]
    fn logical_turn_image_capability_declares_grouping_contract() {
        let value = capabilities_value();
        assert!(
            value["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry.as_str() == Some(VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY))
        );
        assert_eq!(
            value[VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY]["counting_unit"].as_str(),
            Some("logical-turn")
        );
        assert_eq!(
            value[VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY]["message_node_policy"].as_str(),
            Some("group-siblings-of-one-turn-before-counting")
        );
        assert_eq!(
            value[VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY]["image_scan_scope"].as_str(),
            Some("every-message-node-of-the-latest-logical-turn")
        );
        assert_eq!(
            value[VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY]["distinct_turn_delta_policy"].as_str(),
            Some("fail-closed")
        );
        let receipt = SessionReceipt::new(0, 0);
        assert!(
            receipt
                .capabilities
                .iter()
                .any(|entry| entry == VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY)
        );
        let source = include_str!("main.rs");
        assert!(source.contains("println!(\"  {}\", VERIFIED_LOGICAL_TURN_IMAGE_CAPABILITY);"));
    }

    #[test]
    fn backend_response_probe_completes_only_on_finished_fresh_text() {
        // A finished ChatGPT turn expands into several assistant-role nodes
        // (code / thoughts / reasoning_recap / final text) that share one
        // logical turn.  Counting raw assistant-role nodes used to misread
        // this as an identity change; only the single `end_turn` answer after
        // the newest prompt may complete the wait.
        let fresh_finished = BackendResponseProbe {
            ok: true,
            conversation_id: "6acede20-a42c-83ee-af58-a14802a5823a".to_string(),
            user_count: 1,
            answer_count: 1,
            answers_after_last_user: 1,
            has_image_after_last_user: false,
            has_in_progress_after_last_user: false,
            last_assistant_id: "08299039-d17c-4de7-9d94-857e41784792".to_string(),
            last_assistant_status: "finished_successfully".to_string(),
            last_assistant_text: "{\"schema_version\":\"2.0\"}".to_string(),
            reason: String::new(),
        };
        assert_eq!(
            assess_backend_response_probe(&fresh_finished, 0),
            BackendResponseDecision::Completed("{\"schema_version\":\"2.0\"}".to_string())
        );

        let four_assistant_nodes_one_answer = BackendResponseProbe {
            answer_count: 1,
            answers_after_last_user: 1,
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&four_assistant_nodes_one_answer, 0),
            BackendResponseDecision::Completed("{\"schema_version\":\"2.0\"}".to_string())
        );

        let second_answer_after_prompt = BackendResponseProbe {
            answer_count: 2,
            answers_after_last_user: 2,
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&second_answer_after_prompt, 0),
            BackendResponseDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );

        let in_progress = BackendResponseProbe {
            last_assistant_status: "in_progress".to_string(),
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&in_progress, 0),
            BackendResponseDecision::Pending
        );

        let empty_text = BackendResponseProbe {
            last_assistant_text: String::new(),
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&empty_text, 0),
            BackendResponseDecision::Pending
        );

        let extra_turn = BackendResponseProbe {
            user_count: 2,
            answer_count: 2,
            answers_after_last_user: 2,
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&extra_turn, 0),
            BackendResponseDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );

        let assistant_not_yet = BackendResponseProbe {
            answer_count: 0,
            answers_after_last_user: 0,
            last_assistant_status: String::new(),
            last_assistant_text: String::new(),
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&assistant_not_yet, 0),
            BackendResponseDecision::Pending
        );

        let prompt_not_yet = BackendResponseProbe {
            user_count: 0,
            answer_count: 0,
            answers_after_last_user: 0,
            last_assistant_status: String::new(),
            last_assistant_text: String::new(),
            ..fresh_finished.clone()
        };
        assert_eq!(
            assess_backend_response_probe(&prompt_not_yet, 0),
            BackendResponseDecision::Pending
        );

        let failed_probe = BackendResponseProbe {
            ok: false,
            reason: "conversation_http_404".to_string(),
            ..fresh_finished
        };
        assert_eq!(
            assess_backend_response_probe(&failed_probe, 0),
            BackendResponseDecision::Pending
        );
    }

    #[test]
    fn backend_finished_text_without_image_requires_every_gate_and_a_stable_assistant_id() {
        let finished = BackendResponseProbe {
            ok: true,
            conversation_id: "conversation-1".to_string(),
            user_count: 1,
            answer_count: 1,
            answers_after_last_user: 1,
            has_image_after_last_user: false,
            has_in_progress_after_last_user: false,
            last_assistant_id: "assistant-1".to_string(),
            last_assistant_status: "finished_successfully".to_string(),
            last_assistant_text: "finished text".to_string(),
            reason: String::new(),
        };
        assert!(is_backend_finished_text_without_image(
            &finished, 0, false, 0
        ));
        assert_eq!(BACKEND_IMAGE_TEXT_ONLY_REQUIRED_POLLS, 3);
        for probe in [
            BackendResponseProbe {
                ok: false,
                ..finished.clone()
            },
            BackendResponseProbe {
                conversation_id: String::new(),
                ..finished.clone()
            },
            BackendResponseProbe {
                user_count: 2,
                ..finished.clone()
            },
            BackendResponseProbe {
                answers_after_last_user: 0,
                ..finished.clone()
            },
            BackendResponseProbe {
                last_assistant_status: "in_progress".to_string(),
                ..finished.clone()
            },
            BackendResponseProbe {
                last_assistant_text: "  ".to_string(),
                ..finished.clone()
            },
            BackendResponseProbe {
                has_image_after_last_user: true,
                ..finished.clone()
            },
            BackendResponseProbe {
                has_in_progress_after_last_user: true,
                ..finished.clone()
            },
        ] {
            assert!(!is_backend_finished_text_without_image(&probe, 0, false, 0));
        }
        assert!(!is_backend_finished_text_without_image(
            &finished, 0, true, 0
        ));
        assert!(!is_backend_finished_text_without_image(
            &finished, 0, false, 1
        ));

        let mut last_assistant_id = None;
        let mut polls = 0;
        advance_backend_image_text_only_streak(
            &mut last_assistant_id,
            &mut polls,
            true,
            "assistant-1",
        );
        assert_eq!(last_assistant_id.as_deref(), Some("assistant-1"));
        assert_eq!(polls, 1);
        advance_backend_image_text_only_streak(
            &mut last_assistant_id,
            &mut polls,
            true,
            "assistant-1",
        );
        assert_eq!(polls, 2);
        advance_backend_image_text_only_streak(
            &mut last_assistant_id,
            &mut polls,
            true,
            "assistant-2",
        );
        assert_eq!(last_assistant_id.as_deref(), Some("assistant-2"));
        assert_eq!(polls, 1);
        advance_backend_image_text_only_streak(
            &mut last_assistant_id,
            &mut polls,
            false,
            "assistant-2",
        );
        assert_eq!(last_assistant_id, None);
        assert_eq!(polls, 0);
    }

    #[test]
    fn backend_mapping_scan_excludes_the_user_image_and_finds_sibling_images_and_progress() {
        let probe_source =
            serde_json::to_string(&build_backend_response_probe_script(Provider::ChatGpt).unwrap())
                .unwrap();
        let js = r#"
const vm = require('node:vm');
const probeSource = __PROBE_SOURCE__;
const userNode = (id, parent) => ({
  id,
  parent,
  message: {
    id,
    author: { role: 'user' },
    create_time: 1,
    status: 'finished_successfully',
    content: {
      content_type: 'multimodal_text',
      parts: [{ asset_pointer: 'file-service://S01.png' }],
    },
    metadata: { attachments: [{ mime_type: 'image/png' }] },
  },
});
const textAnswer = (id, parent) => ({
  id,
  parent,
  message: {
    id,
    author: { role: 'assistant' },
    create_time: 2,
    end_turn: true,
    status: 'finished_successfully',
    content: { content_type: 'text', parts: ['已完成'] },
    metadata: {},
  },
});
const imageSibling = (id, parent, authorRole) => ({
  id,
  parent,
  message: {
    id,
    author: { role: authorRole },
    create_time: 1.5,
    status: 'finished_successfully',
    content: authorRole === 'tool'
      ? { content_type: 'text', parts: [{ asset_pointer: 'file-service://candidate-a.png' }] }
      : { content_type: 'multimodal_text', parts: ['候選圖'] },
    metadata: authorRole === 'assistant'
      ? { attachments: [{ mime_type: 'image/png' }] }
      : {},
  },
});
const inProgressSibling = (id, parent) => ({
  id,
  parent,
  message: {
    id,
    author: { role: 'assistant' },
    create_time: 1.5,
    status: 'in_progress',
    content: { content_type: 'text', parts: ['仍在處理'] },
    metadata: {},
  },
});
const nullDalleAnswer = (id, parent) => ({
  id,
  parent,
  message: {
    id,
    author: { role: 'assistant' },
    create_time: 2,
    end_turn: true,
    status: 'finished_successfully',
    content: { content_type: 'text', parts: ['已完成'] },
    metadata: { dalle: null },
  },
});
const makeData = (kind) => {
  const mapping = {
    u1: userNode('u1', null),
    a1: textAnswer('a1', 'u1'),
  };
  if (kind === 'sibling_images') {
    mapping.tool1 = imageSibling('tool1', 'u1', 'tool');
    mapping.b1 = imageSibling('b1', 'u1', 'assistant');
  }
  if (kind === 'sibling_in_progress') {
    mapping.b1 = inProgressSibling('b1', 'u1');
  }
  if (kind === 'null_dalle') {
    mapping.a1 = nullDalleAnswer('a1', 'u1');
  }
  return { mapping, current_node: 'a1' };
};
const runProbe = async (kind) => {
  const data = makeData(kind);
  const context = {
    window: {
      location: { pathname: '/c/conv-backend-image' },
      __ask_bridge_backend_token_v1: 'test-token',
    },
    fetch: async (url) => {
      if (url !== '/backend-api/conversation/conv-backend-image') {
        throw new Error(`unexpected fetch: ${url}`);
      }
      return { ok: true, status: 200, json: async () => data };
    },
    AbortController,
    setTimeout,
    clearTimeout,
    URL,
  };
  const probe = vm.runInNewContext(probeSource, context);
  return await probe();
};
(async () => {
  const results = {
    user_image: await runProbe('user_image'),
    sibling_images: await runProbe('sibling_images'),
    sibling_in_progress: await runProbe('sibling_in_progress'),
    null_dalle: await runProbe('null_dalle'),
  };
  console.log(JSON.stringify(results));
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
"#
        .replace("__PROBE_SOURCE__", &probe_source);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run ChatGPT backend mapping probe test");
        assert!(
            output.status.success(),
            "node ChatGPT backend mapping probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("parse ChatGPT backend mapping probe output");
        assert_eq!(
            parsed["user_image"]["has_image_after_last_user"], false,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["user_image"]["has_in_progress_after_last_user"], false,
            "parsed={parsed}"
        );
        assert_eq!(parsed["user_image"]["user_count"], 1, "parsed={parsed}");
        assert_eq!(
            parsed["user_image"]["answers_after_last_user"], 1,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["user_image"]["last_assistant_text"], "已完成",
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["sibling_images"]["has_image_after_last_user"], true,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["sibling_images"]["has_in_progress_after_last_user"], false,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["sibling_in_progress"]["has_in_progress_after_last_user"], true,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["sibling_in_progress"]["has_image_after_last_user"], false,
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["null_dalle"]["has_image_after_last_user"], false,
            "parsed={parsed}"
        );
    }

    #[test]
    fn chatgpt_escape_wrapper_is_unwrapped_only_when_it_wraps_everything() {
        assert_eq!(
            strip_chatgpt_escape_wrapper("<escape>{\"ok\": true}</escape>"),
            "{\"ok\": true}"
        );
        assert_eq!(
            strip_chatgpt_escape_wrapper("  <escape>  raw text  </escape>\n"),
            "raw text"
        );
        assert_eq!(
            strip_chatgpt_escape_wrapper("<escape><escape>nested</escape></escape>"),
            "nested"
        );
        assert_eq!(
            strip_chatgpt_escape_wrapper("{\"ok\": true}"),
            "{\"ok\": true}"
        );
        assert_eq!(
            strip_chatgpt_escape_wrapper("<escape>unterminated"),
            "<escape>unterminated"
        );
        assert_eq!(
            strip_chatgpt_escape_wrapper("prefix <escape>value</escape> suffix"),
            "prefix <escape>value</escape> suffix"
        );
    }

    #[test]
    fn chatgpt_transport_envelope_decodes_only_the_exact_observed_shape() {
        let envelope = concat!(
            "{\"alpha\":1,\\\n",
            "&#x20;\"beta\":\"&#x20;\u{4e2d}\",\\\n",
            "&#x20;&#x20;\"gamma\":[true,false]\\\n",
            "}"
        );
        assert_eq!(
            decode_chatgpt_transport_envelope(envelope),
            "{\"alpha\":1,\"beta\":\"&#x20;\u{4e2d}\",\"gamma\":[true,false]}"
        );

        let nested_escape = format!("<escape>{envelope}</escape>");
        assert_eq!(
            decode_chatgpt_transport_envelope(&strip_chatgpt_escape_wrapper(&nested_escape)),
            "{\"alpha\":1,\"beta\":\"&#x20;\u{4e2d}\",\"gamma\":[true,false]}"
        );
    }

    #[test]
    fn chatgpt_transport_envelope_leaves_non_matching_text_unchanged() {
        let normal_json = "{\"ok\":true}";
        assert_eq!(decode_chatgpt_transport_envelope(normal_json), normal_json);

        let unknown_entity = "{\"alpha\":1,\\\n&lt;\"beta\":2\\\n}";
        assert_eq!(
            decode_chatgpt_transport_envelope(unknown_entity),
            unknown_entity
        );

        let partial = "{\"alpha\":1,\\\n&#x20;\"beta\":2";
        assert_eq!(decode_chatgpt_transport_envelope(partial), partial);

        let mixed_prose = "Here is the answer:\n{\"alpha\":1,\\\n&#x20;\"beta\":2\\\n}";
        assert_eq!(decode_chatgpt_transport_envelope(mixed_prose), mixed_prose);
    }

    #[test]
    fn chatgpt_transport_envelope_does_not_decode_entity_inside_json_string() {
        let text = "{\"alpha\":\"value\\\n&#x20;still-the-same-string\\\n}";
        assert_eq!(decode_chatgpt_transport_envelope(text), text);
    }

    #[test]
    fn structured_failure_diagnostic_has_only_allowlisted_tokens() {
        let expected = [
            "lease_unavailable",
            "runtime_preflight_failed",
            "chrome_start_failed",
            "provider_tab_failed",
            "mcp_transport_failed",
            "session_receipt_failed",
            "unclassified_failure",
        ];
        for (code, expected_token) in StructuredDiagnosticCode::ALL.iter().zip(expected) {
            assert_eq!(code.token(), expected_token);
            let line = format_structured_diagnostic(*code);
            let fields = line.split_whitespace().collect::<Vec<_>>();
            assert_eq!(fields.len(), 4);
            assert_eq!(fields[0], "ASK_BRIDGE_DIAGNOSTIC");
            assert_eq!(fields[1], "v1");
            assert_eq!(fields[2], format!("code={expected_token}"));
            assert!(fields[3].starts_with("stage="));
        }
    }

    #[test]
    fn fallback_diagnostic_is_emitted_only_before_receipt_creation() {
        assert_eq!(
            fallback_structured_diagnostic("unexpected application error", false),
            Some(StructuredDiagnosticCode::UnclassifiedFailure)
        );
        assert_eq!(
            fallback_structured_diagnostic("MCP request timed out after 30s", false),
            Some(StructuredDiagnosticCode::McpTransportFailed)
        );
        assert_eq!(
            fallback_structured_diagnostic("unexpected application error", true),
            None
        );
        assert_eq!(
            fallback_structured_diagnostic("MCP request timed out after 30s", true),
            None
        );
    }

    #[test]
    fn chatgpt_slider_state_parser_rejects_invalid_or_unverified_state() {
        let invalid = serde_json::json!({
            "found": true,
            "min": 0,
            "max": 2,
            "now": 3,
            "matched": true,
            "announcement_present": true
        });
        assert!(parse_chatgpt_slider_state(&invalid).is_err());

        let valid_unmatched = serde_json::json!({
            "found": true,
            "min": 0,
            "max": 2,
            "now": 1,
            "matched": false,
            "announcement_present": true,
            "marker_present": false,
            "marker_count": 0,
            "role_evidence": "missing",
            "state_owner_relation": null,
            "focus_owner_relation": "state_owner",
            "focused": true
        });
        let state = parse_chatgpt_slider_state(&valid_unmatched).unwrap();
        assert_eq!(state.now, 1);
        assert!(!state.matched);
    }

    #[test]
    fn private_session_receipt_is_atomic_and_mode_600_on_unix() {
        let root = std::env::temp_dir().join(format!("ask-bridge-test-{}", Uuid::new_v4()));
        let path = root.join("sessions").join("receipt.json");
        let receipt = SessionReceipt::new(2, 57_081);
        write_private_json(&path, &receipt).unwrap();
        let persisted: SessionReceipt =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted, receipt);
        assert_eq!(persisted.schema_version, 2);
        assert_eq!(
            persisted.attachment_verification,
            AttachmentVerification::Pending
        );
        assert_eq!(persisted.prompt_submission, PromptSubmission::NotStarted);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn receipt_lifecycle_is_auditable_without_sensitive_values() {
        let root = make_test_dir("receipt_lifecycle");
        let path = root.join("receipt.json");
        let canary = "PRIVATE-PROMPT-BASE64-FILENAME-ACCOUNT";
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join(format!("{canary}.md"));
        std::fs::write(&source, canary.as_bytes()).unwrap();
        let summary = summarize_attachments(&[], &[source.to_string_lossy().to_string()]).unwrap();
        write_private_json(
            &path,
            &SessionReceipt::new(summary.count(), summary.total_bytes),
        )
        .unwrap();

        record_session_receipt_event(&path, SessionReceiptEvent::AttachmentsVerified).unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::PromptIntentRecorded).unwrap();
        let crash_receipt = read_session_receipt(&path).unwrap();
        assert_eq!(
            crash_receipt.prompt_submission,
            PromptSubmission::IntentRecorded
        );
        assert_eq!(
            crash_receipt.attachment_verification,
            AttachmentVerification::Verified
        );

        record_session_receipt_event(&path, SessionReceiptEvent::PromptSubmitted).unwrap();
        let submitted = read_session_receipt(&path).unwrap();
        assert_eq!(submitted.prompt_submission, PromptSubmission::Submitted);
        let serialized = std::fs::read_to_string(&path).unwrap();
        assert!(!serialized.contains(canary));
        let object = serde_json::from_str::<Value>(&serialized)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        for forbidden_key in [
            "prompt",
            "content",
            "base64",
            "path",
            "file_name",
            "account",
            "provider",
            "owned_page_id",
            "pid",
        ] {
            assert!(
                !object.contains_key(forbidden_key),
                "receipt leaked forbidden key {forbidden_key}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_json_rejects_symlink_destination_and_parent() {
        use std::os::unix::fs::symlink;

        let root = make_test_dir("private_json_symlink");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let victim = root.join("victim.json");
        std::fs::write(&victim, b"unchanged").unwrap();
        let destination = real.join("receipt.json");
        symlink(&victim, &destination).unwrap();
        assert!(write_private_json(&destination, &SessionReceipt::new(0, 0)).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");

        let linked_parent = root.join("linked");
        symlink(&real, &linked_parent).unwrap();
        assert!(
            write_private_json(
                &linked_parent.join("other.json"),
                &SessionReceipt::new(0, 0)
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attachment_probe_requires_two_stable_complete_observations() {
        let pending = AttachmentProbe {
            expected_count: 2,
            observed_count: 1,
            missing_count: 1,
            unexpected_count: 0,
            uploading: true,
            has_error: false,
            complete: false,
        };
        let complete = AttachmentProbe {
            expected_count: 2,
            observed_count: 2,
            missing_count: 0,
            unexpected_count: 0,
            uploading: false,
            has_error: false,
            complete: true,
        };
        let mut tracker = AttachmentVerificationTracker::new(2);
        assert!(!tracker.observe(pending).unwrap());
        assert!(!tracker.observe(complete.clone()).unwrap());
        assert!(tracker.observe(complete).unwrap());
        assert_eq!(ATTACHMENT_VERIFY_POLL_INTERVAL, Duration::from_millis(500));
        assert_eq!(ATTACHMENT_VERIFY_TIMEOUT, Duration::from_secs(60));
        assert_eq!(ATTACHMENT_REQUIRED_STABLE_PROBES, 2);
    }

    #[test]
    fn attachment_probe_fails_closed_on_error_or_wrong_multiset() {
        let mut tracker = AttachmentVerificationTracker::new(2);
        let error = AttachmentProbe {
            expected_count: 2,
            observed_count: 1,
            missing_count: 1,
            unexpected_count: 0,
            uploading: false,
            has_error: true,
            complete: false,
        };
        assert!(tracker.observe(error).is_err());

        let wrong_multiset = AttachmentProbe {
            expected_count: 2,
            observed_count: 3,
            missing_count: 0,
            unexpected_count: 1,
            uploading: false,
            has_error: false,
            complete: false,
        };
        assert!(!tracker.observe(wrong_multiset).unwrap());
    }

    #[test]
    fn mcp_connect_and_tool_share_one_deterministic_deadline() {
        let started_at = Instant::now();
        let deadline =
            McpOperationDeadline::from_start(started_at, Duration::from_millis(100)).unwrap();

        assert_eq!(
            deadline
                .phase_timeout_at(started_at, MCP_CONNECT_TIMEOUT, "connect")
                .unwrap(),
            Duration::from_millis(100)
        );
        assert_eq!(
            deadline
                .phase_timeout_at(
                    started_at + Duration::from_millis(70),
                    MCP_CALL_TIMEOUT,
                    "tool",
                )
                .unwrap(),
            Duration::from_millis(30)
        );
        let exhausted = deadline
            .phase_timeout_at(
                started_at + Duration::from_millis(100),
                MCP_CALL_TIMEOUT,
                "tool",
            )
            .unwrap_err();
        assert!(exhausted.contains("deadline exhausted"));
    }

    #[test]
    fn attachment_dom_probe_uses_filename_multiset_and_structured_states() {
        let script =
            build_attachment_probe_script(Provider::ChatGpt, &["same.md".into(), "same.md".into()])
                .unwrap();
        assert!(script.contains("expectedNames"));
        assert!(script.contains("missing_count"));
        assert!(script.contains("unexpected_count"));
        assert!(script.contains("uploading"));
        assert!(script.contains("has_error"));
        assert!(script.contains("same.md"));
    }

    #[test]
    fn chatgpt_attachment_probes_exclude_image_chips_and_keep_document_fail_closed() {
        let expected_documents = ["source-test.md".to_string()];
        let baseline = AttachmentBaseline::default();
        let baseline_script =
            build_attachment_baseline_script(Provider::ChatGpt, &expected_documents).unwrap();
        let typed_script = build_typed_attachment_probe_script_with_baseline(
            Provider::ChatGpt,
            &expected_documents,
            &baseline,
        )
        .unwrap();
        let scripts = serde_json::to_string(&serde_json::json!({
            "baseline": baseline_script,
            "typed": typed_script,
        }))
        .unwrap();
        let js = r#"
const vm = require('node:vm');
const scripts = __SCRIPTS__;
const makeImage = (src) => ({
  currentSrc: src,
  src,
  complete: true,
  naturalWidth: 512,
  naturalHeight: 512,
  getBoundingClientRect: () => ({ width: 50, height: 50 }),
});
const makeTile = (label, text = '', imgs = []) => ({
  innerText: text,
  textContent: text,
  getAttribute: (name) => (name === 'aria-label' ? label : ''),
  getBoundingClientRect: () => ({ width: 50, height: 50 }),
  querySelector: (selector) => (selector === 'img' ? imgs[0] || null : null),
  querySelectorAll: (selector) => (selector === 'img' ? imgs : []),
  contains: () => false,
});
const makeTiles = (kind) => {
  const tiles = [
    makeTile('', 'source-test.md'),
    makeTile('S01(20261124-032909).png', '', [makeImage('blob:https://chatgpt.com/S01')]),
  ];
  if (kind === 'pdf') {
    tiles.push(makeTile('', 'unexpected.pdf', [makeImage('blob:https://chatgpt.com/unexpected-pdf')]));
  }
  if (kind === 'extra_png') {
    tiles.push(makeTile('extra.png', '', [makeImage('blob:https://chatgpt.com/extra-png')]));
  }
  return tiles;
};
const runProbe = (source, kind) => {
  const tiles = makeTiles(kind);
  const root = {
    querySelectorAll(selector) {
      if (selector.includes('group/composer-attachment') || selector.includes('file-chip')) return tiles;
      if (selector.includes('[data-testid*="image"]') || selector.includes('uploader-image-preview')) return tiles;
      return [];
    },
  };
  const composer = {
    getBoundingClientRect: () => ({ width: 300, height: 80 }),
    closest: () => root,
    parentElement: root,
  };
  const document = {
    body: {},
    documentElement: {},
    querySelector: () => composer,
  };
  return vm.runInNewContext(source, {
    document,
    window: {
      getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
    },
  })();
};
const results = {};
for (const kind of ['clean', 'pdf', 'extra_png']) {
  results[kind] = {
    baseline: runProbe(scripts.baseline, kind),
    typed: runProbe(scripts.typed, kind),
  };
}
console.log(JSON.stringify(results));
"#
        .replace("__SCRIPTS__", &scripts);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run ChatGPT attachment probe test");
        assert!(
            output.status.success(),
            "node ChatGPT attachment probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse ChatGPT attachment probe output");
        assert_eq!(
            parsed["clean"]["baseline"]["document_counts"]["source-test.md"],
            1
        );
        assert_eq!(parsed["clean"]["baseline"]["unmatched_doc_count"], 0);
        assert_eq!(parsed["clean"]["baseline"]["image_count"], 1);
        assert_eq!(parsed["clean"]["typed"]["document_count"], 1);
        assert_eq!(parsed["clean"]["typed"]["missing_documents"], 0);
        assert_eq!(parsed["clean"]["typed"]["unexpected_documents"], 0);
        assert_eq!(parsed["clean"]["typed"]["image_count"], 1);
        assert_eq!(parsed["clean"]["typed"]["image_loaded"], true);
        assert_eq!(parsed["pdf"]["baseline"]["unmatched_doc_count"], 1);
        assert_eq!(parsed["pdf"]["typed"]["document_count"], 1);
        assert_eq!(parsed["pdf"]["typed"]["unexpected_documents"], 1);
        assert_eq!(parsed["extra_png"]["typed"]["document_count"], 1);
        assert_eq!(parsed["extra_png"]["typed"]["unexpected_documents"], 0);
        assert_eq!(parsed["extra_png"]["typed"]["image_count"], 2);

        let verify_source = shipped_function_source("verify_typed_attachment_completion");
        assert!(verify_source.contains(
            "Typed attachment verification timeout diagnostic: docs={} missing={} unexpected={} images={} loaded={} uploading={} error={}"
        ));
    }

    #[test]
    fn gemini_document_only_probe_forwards_image_baseline_and_rejects_unexpected_new_images() {
        let baseline = AttachmentBaseline {
            image_srcs: vec!["https://example.invalid/baseline.png".to_string()],
            ..AttachmentBaseline::default()
        };
        let script = build_attachment_probe_script_with_baseline(
            Provider::Gemini,
            &["report.md".to_string()],
            &baseline,
        )
        .unwrap();
        let js = format!(
            r#"
const makeNode = (text, imgs = []) => ({{
  textContent: text,
  innerText: text,
  getAttribute: () => '',
  getBoundingClientRect: () => ({{ width: 50, height: 24 }}),
  matches: () => false,
  closest: () => null,
  querySelector: (sel) => (sel === 'img' && imgs.length > 0 ? imgs[0] : null),
  querySelectorAll: (sel) => (sel === 'img' ? imgs : []),
  children: [],
  parentElement: null,
}});
const makeRoot = (imgSrcs) => {{
  const imgs = imgSrcs.map((s) => ({{
    currentSrc: s,
    src: s,
    complete: true,
    naturalWidth: 100,
    naturalHeight: 100,
    getBoundingClientRect: () => ({{ width: 50, height: 50 }}),
  }}));
  const docChip = makeNode('report.md');
  const imgContainers = imgs.map((im) => makeNode('', [im]));
  return {{
    querySelectorAll: (sel) => {{
      if (sel.includes('img')) return imgContainers;
      if (sel.includes('chip') || sel.includes('attachment')) return [docChip, ...imgContainers];
      return [];
    }},
  }};
}};
global.window = {{
  getComputedStyle: () => ({{ display: 'block', visibility: 'visible', opacity: '1' }}),
}};
const runProbe = (imgSrcs) => {{
  const root = makeRoot(imgSrcs);
  const composerEl = {{
    getBoundingClientRect: () => ({{ width: 300, height: 80 }}),
    closest: () => null,
    parentElement: root,
  }};
  global.document = {{
    body: {{}},
    documentElement: {{}},
    querySelector: (sel) => (sel.includes('rich-textarea') ? composerEl : null),
  }};
  return ({script})();
}};
const okRes = runProbe(['https://example.invalid/baseline.png']);
const badRes = runProbe(['https://example.invalid/baseline.png', 'https://example.invalid/unexpected.png']);
const profileRes = runProbe(['https://example.invalid/baseline.png', 'https://lh3.googleusercontent.com/profile.png']);
console.log(JSON.stringify({{ okRes, badRes, profileRes }}));
"#,
        );
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run node probe test");
        assert!(
            output.status.success(),
            "node probe test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse probe output json");
        assert_eq!(parsed["okRes"]["complete"], true, "parsed={parsed}");
        assert_eq!(parsed["okRes"]["unexpected_count"], 0);
        assert_eq!(parsed["badRes"]["complete"], false);
        assert!(parsed["badRes"]["unexpected_count"].as_u64().unwrap_or(0) > 0);
        assert_eq!(parsed["profileRes"]["complete"], false);
        assert!(
            parsed["profileRes"]["unexpected_count"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
    }

    #[test]
    fn gemini_document_only_probe_uses_innermost_nested_attachment_boundary() {
        let baseline = AttachmentBaseline::default();
        let script = build_attachment_probe_script_with_baseline(
            Provider::Gemini,
            &["report.md".to_string()],
            &baseline,
        )
        .unwrap();
        let typed_script = build_typed_attachment_probe_script_with_baseline(
            Provider::Gemini,
            &["report.md".to_string()],
            &baseline,
        )
        .unwrap();
        let projection_module = serde_json::to_string(&format!(
            "{}/src/gemini_attachment_projection.js",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let js = r#"
const projection = require(__PROJECTION_MODULE__);
const makeImage = (src, testid = '') => ({
  currentSrc: src,
  src,
  complete: true,
  naturalWidth: 512,
  naturalHeight: 512,
  matches: (selector) => Boolean(testid)
    && selector.includes('[data-testid*="avatar"')
    && testid.toLowerCase().includes('avatar'),
  getAttribute: (name) => (name === 'data-testid' ? testid : ''),
  getBoundingClientRect: () => ({ width: 50, height: 50 }),
  querySelectorAll: () => [],
  parentElement: null,
});
const makeNode = (attrs = {}) => {
  const node = {
    textContent: '',
    innerText: '',
    imgs: [],
    children: [],
    parentElement: null,
    getAttribute: (name) => attrs[name] || '',
    getBoundingClientRect: () => ({ width: 50, height: 24 }),
    matches: (selector) => {
      const testid = String(attrs['data-testid'] || '').toLowerCase();
      return Boolean(testid)
        && selector.includes('[data-testid*="avatar"')
        && testid.includes('avatar');
    },
    querySelector: (selector) => (selector === 'img' ? node.imgs[0] || null : null),
    querySelectorAll: (selector) => (selector === 'img' ? node.imgs : []),
    contains: (other) => other === node
      || node.imgs.includes(other)
      || node.children.some((child) => child === other || (typeof child.contains === 'function' && child.contains(other))),
  };
  return node;
};
const makeRoot = (kind) => {
  const reportChip = {
    innerText: 'report.md',
    textContent: 'report.md',
    getAttribute: () => '',
    querySelector: () => null,
    querySelectorAll: () => [],
    getBoundingClientRect: () => ({ width: 50, height: 24 }),
  };
  const outer = makeNode({ class: 'attachment-list' });
  let inner = null;
  let avatar = null;
  let img = null;
  let extraContainers = [];
  if (kind === 'nested') {
    inner = makeNode({ 'data-testid': 'avatar-attachment-preview' });
    img = makeImage('blob:https://gemini.google.com/thumb-1');
    img.parentElement = inner;
    inner.imgs = [img];
    outer.children = [inner];
  } else if (kind === 'sameImg') {
    img = makeImage('https://lh3.googleusercontent.com/u/0/photo.jpg', 'user-avatar-image');
    img.parentElement = outer;
    outer.imgs = [img];
    extraContainers = [img];
  } else {
    avatar = makeNode({ 'data-testid': 'user-avatar' });
    img = makeImage('https://lh3.googleusercontent.com/u/0/photo.jpg');
    img.parentElement = avatar;
    avatar.imgs = [img];
    outer.children = [avatar];
  }
  outer.imgs = [img];
  const root = {
    querySelectorAll(selector) {
      if (selector.includes('file-chip')) return [reportChip, outer, ...(inner ? [inner] : [])];
      if (selector.includes('[data-testid*="image"]')) {
        return [outer, ...(inner ? [inner] : []), ...extraContainers];
      }
      if (selector.includes('attachment')) return [outer, ...(inner ? [inner] : [])];
      if (selector.includes('uploader-image-preview')) return inner ? [inner] : [];
      return [];
    },
  };
  outer.parentElement = root;
  if (inner) inner.parentElement = outer;
  if (avatar) avatar.parentElement = outer;
  const composer = {
    getBoundingClientRect: () => ({ width: 300, height: 80 }),
    closest: () => null,
    parentElement: root,
  };
  global.window = {
    getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1' }),
  };
  global.document = {
    body: {},
    documentElement: {},
    querySelector: (selector) => (selector.includes('rich-textarea') ? composer : null),
  };
  return {
    probe: (__PROBE__)(),
    typedProbe: (__TYPED_PROBE__)(),
    preclick: projection.geminiPreClickVerify(root, ['report.md'], 0, {}, () => true),
    preclickMixed: projection.geminiPreClickVerify(root, ['report.md'], 1, {}, () => true),
  };
};
console.log(JSON.stringify({
  nested: makeRoot('nested'),
  avatar: makeRoot('avatar'),
  sameImg: makeRoot('sameImg'),
}));
"#
        .replace("__PROJECTION_MODULE__", &projection_module)
        .replace("__PROBE__", &script)
        .replace("__TYPED_PROBE__", &typed_script);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output()
            .expect("run nested node probe test");
        assert!(
            output.status.success(),
            "nested node probe test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse nested probe output json");
        assert_eq!(
            parsed["nested"]["probe"]["complete"], false,
            "parsed={parsed}"
        );
        assert!(
            parsed["nested"]["probe"]["unexpected_count"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        assert_eq!(parsed["nested"]["preclick"]["ok"], false);
        assert_eq!(
            parsed["nested"]["preclick"]["reason"],
            "unexpected_image_before_click"
        );
        assert_eq!(
            parsed["avatar"]["probe"]["complete"], true,
            "parsed={parsed}"
        );
        assert_eq!(parsed["avatar"]["probe"]["unexpected_count"], 0);
        assert_eq!(parsed["avatar"]["preclick"]["ok"], true);
        assert_eq!(
            parsed["sameImg"]["probe"]["complete"], true,
            "parsed={parsed}"
        );
        assert_eq!(parsed["sameImg"]["probe"]["unexpected_count"], 0);
        assert_eq!(parsed["sameImg"]["typedProbe"]["image_count"], 0);
        assert_eq!(parsed["sameImg"]["typedProbe"]["image_loaded"], false);
        assert_eq!(parsed["sameImg"]["preclick"]["ok"], true);
        assert_eq!(parsed["sameImg"]["preclickMixed"]["ok"], false);
        assert_eq!(
            parsed["sameImg"]["preclickMixed"]["reason"],
            "image_mismatch_or_not_loaded_before_click"
        );

        let mixed_expectations = AttachmentExpectations::new(
            &["report.md".to_string()],
            &["missing-reference.png".to_string()],
        )
        .unwrap();
        let typed_probe: TypedAttachmentProbe =
            serde_json::from_value(parsed["sameImg"]["typedProbe"].clone()).unwrap();
        let mut tracker = TypedAttachmentTracker::new(&mixed_expectations);
        assert!(!tracker.observe(&typed_probe, &mixed_expectations).unwrap());
    }

    #[test]
    fn gemini_completion_probe_and_download_verify_share_turn_grouping() {
        let probe_script = build_response_probe_script(
            Provider::Gemini,
            &ResponseBaseline {
                initial_user_count: 0,
                initial_assistant_count: 0,
                ownership_token: "response-token".to_string(),
            },
        )
        .unwrap();
        let probe_json = serde_json::to_string(&probe_script).unwrap();
        let download_module = serde_json::to_string(&format!(
            "{}/src/gemini_download.js",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let js = format!(
            r#"
const vm = require('node:vm');
const helpers = require({download_module});
const turnScope = {{
  tagName: 'DIV',
  innerHTML: 'turn-shared',
  getAttribute(name) {{ return name === 'data-turn-key' ? 'turn-shared' : ''; }},
  closest(selector) {{ return selector === '[data-turn-key]' ? this : null; }},
  querySelector() {{ return null; }},
  querySelectorAll() {{ return []; }},
}};
const makeResponse = (id, text) => ({{
  tagName: 'MODEL-RESPONSE',
  textContent: text,
  innerHTML: text,
  children: [],
  childNodes: [],
  classList: [],
  getAttribute(name) {{
    if (name === 'data-response-id') return id;
    if (name === 'aria-busy' || name === 'data-loading') return 'false';
    return '';
  }},
  closest(selector) {{
    if (selector === 'model-response') return this;
    if (selector === '[data-turn-key]') return turnScope;
    return null;
  }},
  querySelector() {{ return null; }},
  querySelectorAll() {{ return []; }},
  getBoundingClientRect: () => ({{ width: 600, height: 100 }}),
}});
const responseOne = makeResponse('resp-1', 'first fragment');
const responseTwo = makeResponse('resp-2', 'second fragment');
const userQuery = {{
  tagName: 'USER-QUERY',
  textContent: 'draw it',
  innerHTML: 'draw it',
  closest(selector) {{ return selector === '[data-turn-key]' ? turnScope : null; }},
  querySelectorAll() {{ return []; }},
}};
const generatedContainer = {{
  tagName: 'GENERATED-IMAGE',
  parentElement: responseTwo,
  getAttribute(name) {{ return name === 'data-artifact-id' ? 'art-1' : ''; }},
  matches: () => false,
  closest: () => null,
  querySelectorAll() {{ return []; }},
}};
const generatedImage = {{
  tagName: 'IMG',
  complete: true,
  naturalWidth: 512,
  naturalHeight: 512,
  currentSrc: 'https://lh3.googleusercontent.com/generated-1.png',
  src: 'https://lh3.googleusercontent.com/generated-1.png',
  parentElement: generatedContainer,
  getAttribute(name) {{ return name === 'src' ? this.src : ''; }},
  getBoundingClientRect: () => ({{ width: 512, height: 512 }}),
  closest: () => null,
}};
responseTwo.querySelectorAll = (selector) => (
  String(selector).includes('generated-image') ? [generatedImage] : []
);
turnScope.querySelectorAll = (selector) => {{
  if (String(selector).includes('[data-response-id]') || String(selector).includes('[data-artifact-id]')) {{
    return [responseOne, responseTwo, generatedContainer];
  }}
  return [];
}};
const document = {{
  querySelector: () => null,
  querySelectorAll(selector) {{
    if (selector === 'model-response') return [responseOne, responseTwo];
    if (selector === 'user-query') return [userQuery];
    return [];
  }},
}};
const context = {{
  URL,
  document,
  window: {{
    location: {{
      origin: 'https://gemini.google.com',
      pathname: '/app/conv-1',
      href: 'https://gemini.google.com/app/conv-1',
    }},
    document,
    __ask_bridge_response_owner_v1: 'response-token',
    getComputedStyle: () => ({{ display: 'block', visibility: 'visible', opacity: '1' }}),
  }},
}};
const probe = vm.runInNewContext({probe_json}, context)();
const expected = {{
  turn_id: probe.turn_id,
  conversation_id: probe.conversation_id,
  user_count: probe.user_count,
  assistant_count: probe.assistant_count,
  artifact_ids: probe.artifact_ids,
  image_candidates: probe.image_candidates,
}};
const verify = vm.runInNewContext(helpers.buildVerifyProjectionExpression(expected), context);
console.log(JSON.stringify({{ probe, verify }}));
"#,
            download_module = download_module,
            probe_json = probe_json,
        );
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .env("ASK_BRIDGE_DOWNLOAD_NO_AUTORUN", "1")
            .output()
            .expect("run shared Gemini turn grouping test");
        assert!(
            output.status.success(),
            "node shared grouping test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse shared grouping output");
        assert_eq!(parsed["probe"]["assistant_count"], 1, "parsed={parsed}");
        assert_eq!(parsed["probe"]["user_count"], 1, "parsed={parsed}");
        assert_eq!(parsed["probe"]["turn_id"], "turn-shared", "parsed={parsed}");
        assert_eq!(
            parsed["probe"]["artifact_ids"],
            serde_json::json!(["art-1", "resp-1", "resp-2"]),
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["probe"]["image_candidates"],
            serde_json::json!([{
                "artifactId": "art-1",
                "src": "https://lh3.googleusercontent.com/generated-1.png",
                "naturalWidth": 512,
                "naturalHeight": 512,
            }]),
            "parsed={parsed}"
        );
        assert_eq!(parsed["verify"]["ok"], true, "parsed={parsed}");
        assert_eq!(parsed["verify"]["turnId"], "turn-shared", "parsed={parsed}");
        assert_eq!(
            parsed["verify"]["artifactIds"], parsed["probe"]["artifact_ids"],
            "parsed={parsed}"
        );
        assert_eq!(
            parsed["verify"]["candidates"], parsed["probe"]["image_candidates"],
            "parsed={parsed}"
        );
    }

    #[test]
    fn native_upload_success_skips_fallback_and_failure_uses_it_once() {
        let calls = std::cell::RefCell::new(Vec::new());
        run_native_then_fallback(
            || {
                calls.borrow_mut().push("native");
                Ok(())
            },
            || {
                calls.borrow_mut().push("fallback");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*calls.borrow(), vec!["native"]);

        calls.borrow_mut().clear();
        run_native_then_fallback(
            || {
                calls.borrow_mut().push("native");
                Err("native unavailable".to_string())
            },
            || {
                calls.borrow_mut().push("fallback");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*calls.borrow(), vec!["native", "fallback"]);
    }

    #[test]
    fn chatgpt_document_policy_does_not_retry_after_ambiguous_upload() {
        assert_eq!(
            document_upload_policy(Provider::ChatGpt),
            DocumentUploadPolicy::NativeOnly
        );
    }

    #[test]
    fn attachment_failure_keeps_prompt_not_started_and_never_submits() {
        let root = make_test_dir("attachment_fail_gate");
        let path = root.join("receipt.json");
        write_private_json(&path, &SessionReceipt::new(1, 123)).unwrap();
        let submit_count = std::cell::Cell::new(0);
        let result = execute_verified_prompt_submission(
            Some(&path),
            || Err("upload did not stabilize".to_string()),
            || Ok(7usize),
            || {
                submit_count.set(submit_count.get() + 1);
                Ok("submitted".to_string())
            },
        );
        assert!(result.is_err());
        assert_eq!(submit_count.get(), 0);
        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(
            receipt.attachment_verification,
            AttachmentVerification::Failed
        );
        assert_eq!(receipt.prompt_submission, PromptSubmission::NotStarted);
        assert_eq!(
            receipt.failure_code.as_deref(),
            Some(ATTACHMENT_VERIFICATION_FAILURE_CODE)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uploading_missing_error_and_timeout_gates_never_submit() {
        let not_verified = |probe: AttachmentProbe| {
            let mut tracker = AttachmentVerificationTracker::new(2);
            match tracker.observe(probe) {
                Ok(true) => Ok(()),
                Ok(false) | Err(_) => Err(ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string()),
            }
        };
        let uploading = not_verified(AttachmentProbe {
            expected_count: 2,
            observed_count: 2,
            missing_count: 0,
            unexpected_count: 0,
            uploading: true,
            has_error: false,
            complete: false,
        });
        let missing = not_verified(AttachmentProbe {
            expected_count: 2,
            observed_count: 1,
            missing_count: 1,
            unexpected_count: 0,
            uploading: false,
            has_error: false,
            complete: false,
        });
        let upload_error = not_verified(AttachmentProbe {
            expected_count: 2,
            observed_count: 1,
            missing_count: 1,
            unexpected_count: 0,
            uploading: false,
            has_error: true,
            complete: false,
        });
        let started_at = Instant::now();
        let deadline =
            McpOperationDeadline::from_start(started_at, Duration::from_millis(10)).unwrap();
        let timeout = deadline
            .phase_timeout_at(
                started_at + Duration::from_millis(10),
                MCP_CALL_TIMEOUT,
                "attachment verification",
            )
            .map(|_| ());

        for (case, gate_result) in [
            ("uploading", uploading),
            ("missing", missing),
            ("error", upload_error),
            ("timeout", timeout),
        ] {
            let root = make_test_dir(&format!("attachment_{case}_gate"));
            let path = root.join("receipt.json");
            write_private_json(&path, &SessionReceipt::new(2, 123)).unwrap();
            let submit_count = std::cell::Cell::new(0);
            let result = execute_verified_prompt_submission(
                Some(&path),
                || gate_result,
                || Ok(0usize),
                || {
                    submit_count.set(submit_count.get() + 1);
                    Ok("submitted".to_string())
                },
            );

            assert!(result.is_err(), "{case} must fail closed");
            assert_eq!(submit_count.get(), 0, "{case} must never submit");
            let receipt = read_session_receipt(&path).unwrap();
            assert_eq!(
                receipt.attachment_verification,
                AttachmentVerification::Failed,
                "{case}"
            );
            assert_eq!(
                receipt.prompt_submission,
                PromptSubmission::NotStarted,
                "{case}"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn typed_attachment_tracker_verifies_documents_and_images() {
        let expectations = AttachmentExpectations::new(
            &["report.md".to_string(), "plan.json".to_string()],
            &["style.png".to_string()],
        )
        .unwrap();
        assert_eq!(expectations.document_names.len(), 2);
        assert_eq!(expectations.image_count, 1);

        let mut tracker = TypedAttachmentTracker::new(&expectations);

        // Uploading → not ready.
        assert!(
            !tracker
                .observe(
                    &TypedAttachmentProbe {
                        document_count: 2,
                        image_count: 1,
                        image_loaded: true,
                        uploading: true,
                        provider_error: false,
                        ..Default::default()
                    },
                    &expectations,
                )
                .unwrap()
        );

        // First stable probe → not enough (need 2).
        assert!(
            !tracker
                .observe(
                    &TypedAttachmentProbe {
                        document_count: 2,
                        image_count: 1,
                        image_loaded: true,
                        uploading: false,
                        provider_error: false,
                        ..Default::default()
                    },
                    &expectations,
                )
                .unwrap()
        );

        // Second stable probe → verified.
        assert!(
            tracker
                .observe(
                    &TypedAttachmentProbe {
                        document_count: 2,
                        image_count: 1,
                        image_loaded: true,
                        uploading: false,
                        provider_error: false,
                        ..Default::default()
                    },
                    &expectations,
                )
                .unwrap()
        );

        // Missing/unexpected document mismatch must reject even when count == 2.
        let mut tracker_mismatch = TypedAttachmentTracker::new(&expectations);
        assert!(
            !tracker_mismatch
                .observe(
                    &TypedAttachmentProbe {
                        document_count: 2,
                        missing_documents: 1,
                        unexpected_documents: 1,
                        image_count: 1,
                        image_loaded: true,
                        uploading: false,
                        provider_error: false,
                    },
                    &expectations,
                )
                .unwrap()
        );

        // Missing image → not ready.
        let mut tracker2 = TypedAttachmentTracker::new(&expectations);
        assert!(
            !tracker2
                .observe(
                    &TypedAttachmentProbe {
                        document_count: 2,
                        image_count: 0,
                        image_loaded: false,
                        uploading: false,
                        provider_error: false,
                        ..Default::default()
                    },
                    &expectations,
                )
                .unwrap()
        );

        // Provider error → Err.
        let mut tracker3 = TypedAttachmentTracker::new(&expectations);
        let result = tracker3.observe(
            &TypedAttachmentProbe {
                document_count: 2,
                image_count: 1,
                image_loaded: true,
                uploading: false,
                provider_error: true,
                ..Default::default()
            },
            &expectations,
        );
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "provider_error");
    }

    #[test]
    fn attachment_probe_summary_has_no_sensitive_fields() {
        let expectations =
            AttachmentExpectations::new(&["report.md".to_string()], &["style.png".to_string()])
                .unwrap();
        let probe = TypedAttachmentProbe {
            document_count: 1,
            image_count: 1,
            image_loaded: true,
            uploading: false,
            provider_error: false,
            ..Default::default()
        };
        let summary = AttachmentProbeSummary::new(&expectations, &probe);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("typed_mixed_v1"));
        assert!(json.contains("\"expected_documents\":1"));
        assert!(json.contains("\"expected_images\":1"));
        // No filenames, paths, DOM text or prompts.
        assert!(!json.contains("report.md"));
        assert!(!json.contains("style.png"));
        assert!(!json.contains("/"));
    }

    #[test]
    fn receipt_state_transitions_preserve_additive_attachment_probe() {
        let root = make_test_dir("preserve_attachment_probe");
        let path = root.join("receipt.json");
        write_private_json(
            &path,
            &SessionReceipt::new_for_output(2, 42, ExpectedOutputType::Image),
        )
        .unwrap();
        let expectations =
            AttachmentExpectations::new(&["source.md".to_string()], &["anchor.png".to_string()])
                .unwrap();
        let probe = TypedAttachmentProbe {
            document_count: 1,
            image_count: 1,
            image_loaded: true,
            uploading: false,
            provider_error: false,
            ..Default::default()
        };
        write_attachment_probe_receipt(&path, &AttachmentProbeSummary::new(&expectations, &probe))
            .unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::AttachmentsVerified).unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::PromptIntentRecorded).unwrap();
        record_session_receipt_event(&path, SessionReceiptEvent::PromptSubmitted).unwrap();
        record_session_response_outcome(&path, ResponseCompletion::Completed, 1, None).unwrap();

        let json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            json["attachment_probe"]["expected_documents"].as_u64(),
            Some(1)
        );
        assert_eq!(json["downloaded_image_count"].as_u64(), Some(1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verify_attachments_only_flag_parses() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "chatgpt",
            "--new-tab-preserve-existing",
            "--session-id",
            "00000000-0000-4000-8000-000000000001",
            "--file",
            "report.md",
            "--image",
            "style.png",
            "--verify-attachments-only",
            "placeholder",
        ])
        .unwrap();
        assert!(cli.verify_attachments_only);
        assert_eq!(cli.files, vec!["report.md".to_string()]);
        assert_eq!(cli.images, vec!["style.png".to_string()]);
    }

    #[test]
    fn submit_failure_after_durable_intent_records_safe_and_unknown_outcomes() {
        let safe_root = make_test_dir("submit_intent_safe_gate");
        let safe_path = safe_root.join("receipt.json");
        write_private_json(&safe_path, &SessionReceipt::new(0, 0)).unwrap();
        let safe_result = execute_verified_prompt_submission(
            Some(&safe_path),
            || Ok(()),
            || Ok(0usize),
            || Err(PromptSubmissionFailure::safe("send button unavailable")),
        );
        assert!(safe_result.is_err());
        let safe = read_session_receipt(&safe_path).unwrap();
        assert_eq!(
            safe.attachment_verification,
            AttachmentVerification::Verified
        );
        assert_eq!(safe.prompt_submission, PromptSubmission::IntentRecorded);
        assert_eq!(
            safe.failure_stage.as_deref(),
            Some(PROMPT_SUBMISSION_FAILURE_STAGE)
        );
        assert_eq!(
            safe.failure_code.as_deref(),
            Some(PROMPT_SUBMISSION_PRECLICK_FAILURE_CODE)
        );
        assert_eq!(safe.response_completion, ResponseCompletion::Pending);
        assert_eq!(safe.response_failure_code, None);

        let unknown_root = make_test_dir("submit_intent_unknown_gate");
        let unknown_path = unknown_root.join("receipt.json");
        write_private_json(&unknown_path, &SessionReceipt::new(0, 0)).unwrap();
        let unknown_result = execute_verified_prompt_submission(
            Some(&unknown_path),
            || Ok(()),
            || Ok(0usize),
            || Err(PromptSubmissionFailure::unknown("user turn echo missing")),
        );
        assert!(unknown_result.is_err());
        let unknown = read_session_receipt(&unknown_path).unwrap();
        assert_eq!(
            unknown.attachment_verification,
            AttachmentVerification::Verified
        );
        assert_eq!(unknown.prompt_submission, PromptSubmission::IntentRecorded);
        assert_eq!(
            unknown.failure_stage.as_deref(),
            Some(PROMPT_SUBMISSION_FAILURE_STAGE)
        );
        assert_eq!(
            unknown.failure_code.as_deref(),
            Some(PROMPT_SUBMISSION_UNKNOWN_FAILURE_CODE)
        );
        assert_eq!(unknown.response_completion, ResponseCompletion::Unknown);
        assert_eq!(
            unknown.response_failure_code,
            Some(ResponseFailureCode::PromptSubmissionStateUnknown)
        );

        let safe_json = std::fs::read_to_string(&safe_path).unwrap();
        let unknown_json = std::fs::read_to_string(&unknown_path).unwrap();
        assert!(!safe_json.contains("send button unavailable"));
        assert!(!unknown_json.contains("user turn echo missing"));

        std::fs::remove_dir_all(safe_root).unwrap();
        std::fs::remove_dir_all(unknown_root).unwrap();
    }

    #[test]
    fn provider_lease_is_exclusive_and_private() {
        let root = std::env::temp_dir().join(format!("ask-bridge-lease-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("chatgpt.lease");
        let first = acquire_provider_lease_at(
            &path,
            Provider::ChatGpt,
            "00000000-0000-4000-8000-000000000001",
        )
        .unwrap();
        assert!(
            acquire_provider_lease_at(
                &path,
                Provider::ChatGpt,
                "00000000-0000-4000-8000-000000000002",
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(first);
        let second = acquire_provider_lease_at(
            &path,
            Provider::ChatGpt,
            "00000000-0000-4000-8000-000000000002",
        )
        .unwrap();
        drop(second);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn isolated_binding_rejects_other_page_mutations_and_close() {
        clear_owned_page();
        bind_owned_page("00000000-0000-4000-8000-000000000001", 7).unwrap();
        assert_eq!(owned_page_binding().unwrap().page_id, 7);
        assert!(bind_owned_page("00000000-0000-4000-8000-000000000002", 8).is_err());
        assert!(call_mcp_tool("unused", "close_page", serde_json::json!({"pageId": 2})).is_err());
        assert!(
            call_mcp_tool(
                "unused",
                "new_page",
                serde_json::json!({"url": "https://example.test"})
            )
            .is_err()
        );
        assert!(call_mcp_tool("unused", "select_page", serde_json::json!({"pageId": 8})).is_err());
        clear_owned_page();
    }

    fn completed_receipt() -> SessionReceipt {
        let mut receipt = SessionReceipt::new(0, 0);
        receipt.response_completion = ResponseCompletion::Completed;
        receipt
    }

    fn owned_binding(page_id: usize) -> OwnedPageBinding {
        OwnedPageBinding {
            session_id: "00000000-0000-4000-8000-000000000001".to_string(),
            page_id,
        }
    }

    #[test]
    fn owned_tab_cleanup_decision_enters_for_exact_owned_page() {
        let binding = owned_binding(7);
        assert_eq!(
            decide_owned_tab_cleanup(Some(&binding), Some(&completed_receipt())).unwrap(),
            7
        );
    }

    #[test]
    fn owned_tab_cleanup_decision_refuses_unbounded_and_other_ids() {
        let binding = owned_binding(7);
        let receipt = completed_receipt();
        // Unbounded page (no binding) is refused.
        assert!(decide_owned_tab_cleanup(None, Some(&receipt)).is_err());
        // No receipt is refused.
        assert!(decide_owned_tab_cleanup(Some(&binding), None).is_err());
        // The decision only ever returns the exact owned page ID (7), never an
        // "other" ID.
        assert_eq!(
            decide_owned_tab_cleanup(Some(&binding), Some(&receipt)).unwrap(),
            7
        );
    }

    #[test]
    fn owned_tab_cleanup_decision_refuses_submitted_unknown_and_identity_changed() {
        let binding = owned_binding(7);
        // Submitted/unknown outcome (Pending) is refused.
        assert!(
            decide_owned_tab_cleanup(Some(&binding), Some(&SessionReceipt::new(0, 0))).is_err()
        );
        // Unknown outcome is refused.
        let mut unknown = SessionReceipt::new(0, 0);
        unknown.response_completion = ResponseCompletion::Unknown;
        assert!(decide_owned_tab_cleanup(Some(&binding), Some(&unknown)).is_err());
        // Identity-changed (failure code present) is refused.
        let mut identity_changed = completed_receipt();
        identity_changed.response_failure_code = Some(ResponseFailureCode::ResponseIdentityChanged);
        assert!(decide_owned_tab_cleanup(Some(&binding), Some(&identity_changed)).is_err());
    }

    #[test]
    fn owned_tab_cleanup_decision_refuses_unknown_image_download() {
        let binding = owned_binding(7);
        let mut receipt = completed_receipt();
        receipt.expected_output_type = ExpectedOutputType::Image;
        // Image output with zero downloaded images is an unknown download.
        assert!(decide_owned_tab_cleanup(Some(&binding), Some(&receipt)).is_err());
        // A known download count allows cleanup.
        receipt.downloaded_image_count = 3;
        assert_eq!(
            decide_owned_tab_cleanup(Some(&binding), Some(&receipt)).unwrap(),
            7
        );
    }

    #[test]
    fn owned_tab_cleanup_verifies_page_present_before_close() {
        let present: std::collections::HashSet<usize> = [7usize].into_iter().collect();
        assert!(verify_owned_page_present(7, &present).is_ok());
        // A newly-created / other page (not the owned page) is refused.
        let other: std::collections::HashSet<usize> = [8usize].into_iter().collect();
        assert!(verify_owned_page_present(7, &other).is_err());
        // An empty page list (owned page disappeared) is refused.
        let empty: std::collections::HashSet<usize> = std::collections::HashSet::new();
        assert!(verify_owned_page_present(7, &empty).is_err());
    }

    #[test]
    fn owned_tab_cleanup_refuses_without_mcp_for_unsafe_states() {
        clear_owned_page();
        // No binding: refused before any MCP call.
        assert!(cleanup_owned_page_after_success("unused", None).is_err());
        // Binding but no receipt: refused before any MCP call.
        bind_owned_page("00000000-0000-4000-8000-000000000001", 7).unwrap();
        assert!(cleanup_owned_page_after_success("unused", None).is_err());
        clear_owned_page();
    }

    #[test]
    fn owned_tab_cleanup_failure_is_non_gating_warning() {
        clear_owned_page();
        // No binding -> cleanup refuses -> a warning is returned, not an error
        // that would change the already-verified success result.
        let warning = run_owned_tab_cleanup_warning("unused", None);
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("Warning:"));
        // A completed receipt with no binding is still refused (unbounded
        // page), and the failure is sanitised to a warning.
        let root = make_test_dir("cleanup_non_gating");
        let path = root.join("receipt.json");
        write_private_json(&path, &completed_receipt()).unwrap();
        let warning = run_owned_tab_cleanup_warning("unused", Some(&path));
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("Warning:"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validates_chrome_devtools_mcp_node_versions() {
        for version in [
            "v20.19.0",
            "v20.20.1\r\n",
            "v22.12.0",
            "v22.15.1",
            "v23.0.0",
            "v24.4.1",
        ] {
            assert!(
                validate_node_version_output(version).is_ok(),
                "expected {version:?} to be supported"
            );
        }

        for version in ["v18.20.8", "v20.17.0", "v20.18.9", "v21.7.3", "v22.11.0"] {
            assert!(
                validate_node_version_output(version).is_err(),
                "expected {version:?} to be rejected"
            );
        }
    }

    #[test]
    fn reports_actionable_node_version_errors() {
        let unsupported = validate_node_version_output("v20.17.0").unwrap_err();
        assert!(unsupported.contains("v20.17.0"));
        assert!(unsupported.contains("^20.19.0"));
        assert!(unsupported.contains("reopen the terminal"));

        for output in ["", "20.19", "not-a-version", "v20.19.0.1"] {
            assert!(
                validate_node_version_output(output).is_err(),
                "expected {output:?} to be rejected"
            );
        }
    }

    #[test]
    fn pins_chrome_devtools_mcp_version() {
        // `@latest` makes every npx spawn re-resolve the dist-tag against the
        // npm registry; combined with mcp-cli's timeout-less request wait this
        // hung whole runs (2026-07-11). The package spec must pin a version.
        let config = build_chrome_devtools_server_config(true, true, false);
        let args = config["args"].as_array().expect("args array");
        let pkg = args
            .iter()
            .filter_map(|a| a.as_str())
            .find(|a| a.starts_with("chrome-devtools-mcp"))
            .expect("chrome-devtools-mcp package argument");
        assert!(
            !pkg.ends_with("@latest"),
            "chrome-devtools-mcp must be version-pinned, got {pkg}"
        );
        let version = pkg.rsplit('@').next().unwrap_or_default();
        assert!(
            version.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "expected an explicit pinned version, got {pkg}"
        );
    }

    #[test]
    fn classifies_transport_errors_for_reconnect() {
        // Transport failures earn a session reset + loud error (exact phrases
        // from mcp-cli's StdioClient surface inside CliError's `Details:`
        // line); the call is never replayed — see mcp_error_is_transport...
        for transport in [
            "MCP tool 'click' timed out after 90s",
            "Error [SERVER_CONNECTION_FAILED]: x\n  Details: Failed to send request to process stdin",
            "Error [TOOL_EXECUTION_FAILED]: x\n  Details: Server process exited unexpectedly. Last stderr:\nnpm error",
            "Error [SERVER_CONNECTION_FAILED]: x\n  Details: Stdio response receiver canceled",
            "Failed to start chrome-devtools MCP server: timed out after 120s",
        ] {
            assert!(
                mcp_error_is_transport(transport),
                "expected transport-class error: {transport}"
            );
        }
        // ...application-level tool errors must NOT reset the session — the
        // transport is fine and the caller needs the original error.
        for app_level in [
            "mcp-cli library call failed: Error [TOOL_EXECUTION_FAILED]: Tool \"click\" execution failed\n  Details: element not found",
            "mcp-cli library call failed: Error [TOOL_EXECUTION_FAILED]: Tool \"evaluate_script\" execution failed\n  Details: TypeError: x is undefined",
        ] {
            assert!(
                !mcp_error_is_transport(app_level),
                "expected app-level error to pass through: {app_level}"
            );
        }
    }

    #[test]
    fn piped_stdin_grace_skips_silent_pipe_when_prompt_argument_present() {
        // Agent harnesses (Claude Code / Codex) run commands with a non-tty
        // stdin they may never close; blocking on EOF hung whole runs
        // (2026-07-11). With a prompt argument in hand, a silent pipe must be
        // treated as "no piped input" after the grace period.
        let (_probe_tx, probe_rx) = std::sync::mpsc::channel::<StdinProbe>();
        let (_data_tx, data_rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(50), true)
            .expect("silent pipe should yield empty stdin, not an error");
        assert_eq!(out, "");
    }

    #[test]
    fn piped_stdin_reads_live_pipe_to_eof_when_prompt_argument_present() {
        // A pipe that delivers data keeps the documented combine behavior:
        // `cat notes.md | ask-bridge '摘要'` must still append stdin.
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (data_tx, data_rx) = std::sync::mpsc::channel();
        probe_tx.send(StdinProbe::Data).unwrap();
        data_tx.send(Ok("piped context".to_string())).unwrap();
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(50), true)
            .expect("live pipe should be read");
        assert_eq!(out, "piped context");
    }

    #[test]
    fn piped_stdin_waits_unbounded_when_no_prompt_argument() {
        // Without a prompt argument stdin IS the prompt: keep upstream's
        // unbounded wait even when data arrives long after any grace window.
        let (_probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (data_tx, data_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            let _ = data_tx.send(Ok("stdin is the prompt".to_string()));
        });
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(10), false)
            .expect("unbounded wait should return the piped prompt");
        assert_eq!(out, "stdin is the prompt");
    }

    #[test]
    fn builds_direct_quiet_mcp_configs() {
        fn config_args(config: &serde_json::Value) -> Vec<&str> {
            config["args"]
                .as_array()
                .expect("MCP config should contain an args array")
                .iter()
                .map(|arg| arg.as_str().expect("MCP arguments should be strings"))
                .collect()
        }

        let privacy_canary = "PRIVATE-PROMPT-BASE64-CANARY";
        let quiet_windows = build_chrome_devtools_server_config(true, true, true);
        let verbose_windows = build_chrome_devtools_server_config(false, true, true);
        let quiet_unix = build_chrome_devtools_server_config(true, true, false);
        let quiet_args = config_args(&quiet_windows);
        let verbose_args = config_args(&verbose_windows);

        assert_eq!(quiet_windows["command"].as_str(), Some("npx.cmd"));
        assert_eq!(verbose_windows["command"].as_str(), Some("npx.cmd"));
        assert_eq!(quiet_unix["command"].as_str(), Some("npx"));
        for required in [
            MCP_PACKAGE_SPEC,
            "--browser-url=http://127.0.0.1:9223",
            "--headless",
        ] {
            assert!(quiet_args.contains(&required));
            assert!(verbose_args.contains(&required));
        }
        for args in [&quiet_args, &verbose_args] {
            assert!(!args.contains(&"--logFile"));
            assert!(!args.iter().any(|arg| arg.contains(privacy_canary)));
        }
        assert!(quiet_args.contains(&"--no-usage-statistics"));
        assert!(quiet_args.contains(&"--no-performance-crux"));
        assert!(!verbose_args.contains(&"--no-usage-statistics"));
        assert!(!verbose_args.contains(&"--no-performance-crux"));
        assert!(!quiet_args.iter().any(|arg| arg.contains("2>nul")));
        assert_eq!(quiet_windows["env"]["CI"].as_str(), Some("1"));
        assert!(verbose_windows.get("env").is_none());
    }

    #[test]
    fn private_mcp_config_has_no_raw_log_and_uses_private_permissions() {
        let root = make_test_dir("private_mcp_config");
        let config_dir = root.join("state");
        let path = write_mcp_config_at(&config_dir, true, true, false).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("--logFile"));
        assert!(!content.contains("chrome-devtools-mcp.log"));
        assert!(!content.contains("PRIVATE-PROMPT-BASE64-CANARY"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_script_result_containing_markdown_code_fence() {
        let markdown = "說明\n```rust\nfn main() { println!(\"ok\"); }\n```\n結尾";
        let encoded = serde_json::to_string(markdown).expect("markdown should serialize");
        let result = serde_json::json!({
            "content": [{
                "type": "text",
                "text": format!("Script ran on page and returned:\n```json\n{}\n```", encoded)
            }]
        });

        assert_eq!(
            parse_script_result(&result).expect("script result should parse"),
            serde_json::Value::String(markdown.to_string())
        );
    }

    #[test]
    fn rejects_malformed_script_fence_without_leaking_payload() {
        let secret = "private-response-content";
        let encoded = serde_json::to_string(secret).expect("secret should serialize");

        for text in [
            format!("Script ran on page and returned:\n```json\n{}", encoded),
            format!(
                "Script ran on page and returned:\n```json\n{} trailing-data\n```",
                encoded
            ),
        ] {
            let result = serde_json::json!({
                "content": [{ "type": "text", "text": text }]
            });
            let error = parse_script_result(&result).expect_err("malformed fence should fail");

            assert!(!error.contains(secret));
        }
    }

    #[test]
    fn rejects_malformed_script_shape_without_leaking_payload() {
        let secret = "private-response-content";
        let result = serde_json::json!({
            "content": [{ "type": "text", "unexpected": secret }]
        });
        let error = parse_script_result(&result).expect_err("malformed shape should fail");

        assert!(!error.contains(secret));
        assert!(error.contains("Could not extract text field"));
    }

    fn make_test_dir(name: &str) -> std::path::PathBuf {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "ask_bridge_{}_{}_{}",
            name,
            std::process::id(),
            timestamp
        ))
    }

    #[test]
    fn parses_provider_as_global_argument() {
        let cli = Cli::try_parse_from(["ask-bridge", "--provider", "gemini", "login"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Login)));

        let cli = Cli::try_parse_from(["ask-bridge", "login", "--provider", "gemini"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Login)));
    }

    #[test]
    fn parses_config_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "config", "--provider", "gemini"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Config)));
    }

    #[test]
    fn parses_config_command_without_provider() {
        let cli = Cli::try_parse_from(["ask-bridge", "config"]).unwrap();
        assert_eq!(cli.provider, None);
        assert!(matches!(cli.command, Some(Commands::Config)));
    }

    #[test]
    fn parses_update_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "update"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Update)));
    }

    #[test]
    fn leaves_provider_unset_when_cli_argument_is_missing() {
        let cli = Cli::try_parse_from(["ask-bridge", "hello"]).unwrap();
        assert_eq!(cli.provider, None);
    }

    #[test]
    fn parses_provider_from_config_json() {
        assert_eq!(
            parse_configured_provider(r#"{"provider":"gemini"}"#).unwrap(),
            Some(Provider::Gemini)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"chatgpt"}"#).unwrap(),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"chat-gpt"}"#).unwrap(),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"claude"}"#).unwrap(),
            Some(Provider::Claude)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"claude-ai"}"#).unwrap(),
            Some(Provider::Claude)
        );
        assert_eq!(parse_configured_provider(r#"{}"#).unwrap(), None);
    }

    #[test]
    fn resolves_provider_precedence() {
        assert_eq!(
            effective_provider(Some(Provider::ChatGpt), Some(Provider::Gemini)),
            Provider::ChatGpt
        );
        assert_eq!(
            effective_provider(None, Some(Provider::Gemini)),
            Provider::Gemini
        );
        assert_eq!(effective_provider(None, None), Provider::ChatGpt);
    }

    #[test]
    fn cli_provider_bypasses_invalid_config() {
        let provider = resolve_provider_with(Some(Provider::ChatGpt), || {
            Err("config should not be loaded".to_string())
        })
        .unwrap();

        assert_eq!(provider, Provider::ChatGpt);
    }

    #[test]
    fn resolves_provider_from_config_when_cli_provider_is_missing() {
        let provider = resolve_provider_with(None, || Ok(Some(Provider::Gemini))).unwrap();
        assert_eq!(provider, Provider::Gemini);
    }

    #[test]
    fn rejects_invalid_provider_in_config_json() {
        let err = parse_configured_provider(r#"{"provider":"copilot"}"#).unwrap_err();
        assert!(err.contains("Invalid provider"));
    }

    #[test]
    fn parses_close_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "close"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Close)));
    }

    #[test]
    fn hides_debug_commands_from_help() {
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();

        assert!(!help.contains("\n  open"));
        assert!(!help.contains("\n  get"));
        assert!(!help.contains("\n  dump"));
        assert!(!help.contains("\n  screenshot"));
        assert!(help.contains("\n  login"));
        assert!(help.contains("\n  close"));
        assert!(help.contains("\n  update"));
    }

    #[test]
    fn still_parses_hidden_debug_commands() {
        let cli = Cli::try_parse_from(["ask-bridge", "open"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Open { .. })));

        let cli = Cli::try_parse_from(["ask-bridge", "get"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Get { .. })));

        let cli = Cli::try_parse_from(["ask-bridge", "dump"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Dump)));

        let cli = Cli::try_parse_from(["ask-bridge", "screenshot"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Screenshot)));
    }

    #[test]
    fn parses_verbose_get_command_flag() {
        let url = "https://chatgpt.com/c/6a50fe34-43c0-83ee-ab86-d41adf91625e";
        let cli = Cli::try_parse_from(["ask-bridge", "get", "--verbose", url]).unwrap();
        if let Some(Commands::Get {
            url: parsed_url,
            verbose,
        }) = cli.command
        {
            assert_eq!(parsed_url, Some(url.to_string()));
            assert!(verbose);
        } else {
            panic!("expected get command");
        }
        assert!(!cli.verbose);
    }

    #[test]
    fn rejects_unknown_provider() {
        assert!(Cli::try_parse_from(["ask-bridge", "--provider", "copilot", "hello"]).is_err());
    }

    #[test]
    fn parses_claude_provider_argument() {
        let cli = Cli::try_parse_from(["ask-bridge", "--provider", "claude", "hello"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Claude));
    }

    #[test]
    fn maps_provider_urls() {
        assert_eq!(
            Provider::from_url("https://chatgpt.com/c/abc"),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            Provider::from_url("https://gemini.google.com/app/abc"),
            Some(Provider::Gemini)
        );
        assert_eq!(
            Provider::from_url("https://claude.ai/chat/abc"),
            Some(Provider::Claude)
        );
        assert_eq!(Provider::from_url("https://example.com"), None);
    }

    #[test]
    fn parses_chatgpt_agent_prompt_with_chinese_agent_name() {
        assert_eq!(
            parse_chatgpt_agent_prompt(
                "@智慧 研究多奇數位創意有限公司的發展沿革與創辦人的豐功偉業"
            ),
            Some(ChatGptAgentPrompt {
                agent_mention: "@智慧",
                body: "研究多奇數位創意有限公司的發展沿革與創辦人的豐功偉業"
            })
        );
    }

    #[test]
    fn parses_chatgpt_agent_prompt_with_ten_character_agent_name() {
        assert_eq!(
            parse_chatgpt_agent_prompt("@一二三四五六七八九十 查資料"),
            Some(ChatGptAgentPrompt {
                agent_mention: "@一二三四五六七八九十",
                body: "查資料"
            })
        );
    }

    #[test]
    fn trims_extra_whitespace_between_chatgpt_agent_and_body() {
        assert_eq!(
            parse_chatgpt_agent_prompt("@智慧 \n\t查資料").unwrap().body,
            "查資料"
        );
    }

    #[test]
    fn rejects_invalid_chatgpt_agent_prompt_shapes() {
        assert_eq!(parse_chatgpt_agent_prompt("智慧 查資料"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@ 查資料"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@智慧"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@智慧   "), None);
        assert_eq!(
            parse_chatgpt_agent_prompt("@一二三四五六七八九十甲 查資料"),
            None
        );
    }

    #[test]
    fn extracts_snapshot_uid_from_common_formats() {
        assert_eq!(
            extract_snapshot_uid(r#"- button "上傳檔案" [uid="1_23"]"#),
            Some("1_23".to_string())
        );
        assert_eq!(
            extract_snapshot_uid(r#"- button "Upload file" uid=42"#),
            Some("42".to_string())
        );
    }

    #[test]
    fn finds_snapshot_uid_with_include_and_exclude_terms() {
        let snapshot = r#"
            - button "加入雲端硬碟檔案" [uid="1_10"]
            - menuitem "上傳檔案. 文件、資料、程式碼檔案" [uid="1_11"]
        "#;
        assert_eq!(
            find_snapshot_uid(snapshot, &["上傳檔案"], &["雲端"]),
            Some("1_11".to_string())
        );
    }

    #[test]
    fn allows_gemini_image_and_file_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "gemini",
            "--image",
            "token.png",
            "--file",
            "token.txt",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Gemini, &cli).is_ok());
    }

    #[test]
    fn allows_claude_image_and_file_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "claude",
            "--image",
            "token.png",
            "--file",
            "token.txt",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Claude, &cli).is_ok());
    }

    #[test]
    fn allows_gemini_file_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "gemini",
            "--file",
            "token.txt",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Gemini, &cli).is_ok());
    }

    #[test]
    fn finds_linux_google_chrome_command_from_path() {
        let root = make_test_dir("chrome_path");
        let first_dir = root.join("first");
        let second_dir = root.join("second");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let stable_path = first_dir.join("google-chrome-stable");
        let chrome_path = second_dir.join("google-chrome");
        std::fs::write(&stable_path, "").unwrap();
        std::fs::write(&chrome_path, "").unwrap();

        let path_env = std::env::join_paths([first_dir.as_os_str(), second_dir.as_os_str()])
            .expect("test PATH should be joinable");

        let found = find_linux_chrome_path(Some(path_env.as_os_str()), &[]);

        assert_eq!(found, Some(chrome_path.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn finds_linux_chrome_from_standard_candidates_when_path_misses() {
        let root = make_test_dir("chrome_candidate");
        std::fs::create_dir_all(&root).unwrap();
        let chrome_path = root.join("google-chrome");
        std::fs::write(&chrome_path, "").unwrap();

        let chrome_path_str = chrome_path.to_string_lossy().to_string();
        let candidates = [chrome_path_str.as_str()];

        let found = find_linux_chrome_path(None, &candidates);

        assert_eq!(found, Some(chrome_path_str));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn returns_none_when_linux_chrome_is_missing() {
        assert_eq!(find_linux_chrome_path(None, &[]), None);
    }

    #[test]
    fn matches_profile_argument_with_quotes_and_slashes() {
        let command = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9223 "--user-data-dir=C:\Users\Will\.config\ask-bridge\chrome-profile""#;
        let profile_path = r"C:/Users/Will/.config/ask-bridge/chrome-profile";

        assert!(command_uses_profile(command, profile_path));
    }

    #[test]
    fn matches_profile_argument_when_value_is_separated_by_space() {
        let command = r#"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9223 --user-data-dir /Users/will/.config/ask-bridge/chrome-profile"#;
        let profile_path = "/Users/will/.config/ask-bridge/chrome-profile";

        assert!(command_uses_profile(command, profile_path));
    }

    #[test]
    fn rejects_different_profile_argument() {
        let command = r#"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9223 --user-data-dir=/Users/will/.config/other/chrome-profile"#;
        let profile_path = "/Users/will/.config/ask-bridge/chrome-profile";

        assert!(!command_uses_profile(command, profile_path));
    }

    #[test]
    fn rejects_profile_and_marker_prefixes_with_extra_suffixes() {
        let profile_path = r"C:\Users\Will\.config\ask-bridge\chrome-profile";
        let profile_copy =
            r#"chrome.exe --user-data-dir=C:\Users\Will\.config\ask-bridge\chrome-profile-copy"#;
        let marker_copy = "chrome.exe --ask-bridge-instance-copy";

        assert!(!command_uses_profile(profile_copy, profile_path));
        assert!(!command_identifies_ask_chrome(marker_copy, profile_path));
    }

    #[test]
    fn composer_without_account_or_auth_controls_is_unknown() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::Unknown);
    }

    #[test]
    fn chatgpt_login_signals_wait_for_ambiguous_auth_shell() {
        let script = Provider::ChatGpt.login_signals_js();

        assert!(script.starts_with("async () =>"));
        assert!(script.contains("earliestDecision"));
        assert!(script.contains("stableSince"));
        assert!(script.contains("let stable = false"));
        assert!(script.contains("JSON.stringify(nextSignals)"));
        assert!(script.contains("await new Promise"));
        assert!(script.contains("Date.now() + 5000"));
        assert!(script.contains("return { ...signals, stable }"));
    }

    #[test]
    fn chatgpt_login_signals_prefer_the_visible_account_control() {
        let script = Provider::ChatGpt.login_signals_js();

        assert!(script.contains("const firstVisible = (selectors) =>"));
        assert!(script.contains("const composer = firstVisible(["));
        assert!(script.contains("const accountMenu = firstVisible(["));
        assert!(script.contains(r#"'[data-composer-markdown][contenteditable="true"]'"#));
        assert!(script.contains("'button[aria-label*=\"個人檔案\"]'"));
        assert!(script.contains("'button[aria-label*=\"个人资料\"]'"));
        assert!(
            !script.contains("document.querySelector('button[aria-label*=\"個人檔案\"]')"),
            "the account probe must not lock onto the first matching element, because ChatGPT renders hidden duplicates"
        );
    }

    #[test]
    fn account_control_has_logged_in_state() {
        let signals = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::LoggedIn);
    }

    #[test]
    fn auth_control_or_auth_path_has_logged_out_state() {
        let visible_auth_control = LoginSignals {
            account: false,
            auth_control: true,
            auth_path: false,
            composer: true,
            stable: true,
        };
        let auth_path = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: true,
            composer: false,
            stable: false,
        };

        assert_eq!(
            visible_auth_control.state(Provider::ChatGpt),
            LoginState::LoggedOut
        );
        assert_eq!(auth_path.state(Provider::ChatGpt), LoginState::LoggedOut);
    }

    #[test]
    fn empty_login_signals_have_unknown_state() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: false,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::Unknown);
    }

    #[test]
    fn unstable_chatgpt_signals_never_block_or_confirm_login() {
        for signals in [
            LoginSignals {
                account: false,
                auth_control: true,
                auth_path: false,
                composer: true,
                stable: false,
            },
            LoginSignals {
                account: false,
                auth_control: false,
                auth_path: false,
                composer: true,
                stable: false,
            },
        ] {
            assert_eq!(signals.state(Provider::ChatGpt), LoginState::Unknown);
        }
    }

    #[test]
    fn auth_path_overrides_stale_account_control() {
        let signals = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: true,
            composer: true,
            stable: false,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::LoggedOut);
    }

    #[test]
    fn gemini_composer_without_account_remains_unknown() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::Gemini), LoginState::Unknown);
    }

    #[test]
    fn prefers_logged_in_provider_page_over_selected_page() {
        let pages = [
            PageLoginState {
                id: 2,
                selected: true,
                login_state: LoginState::LoggedOut,
            },
            PageLoginState {
                id: 7,
                selected: false,
                login_state: LoginState::LoggedIn,
            },
        ];

        assert_eq!(preferred_provider_page_id(&pages), Some(7));
    }

    #[test]
    fn falls_back_to_selected_provider_page_when_none_are_logged_in() {
        let pages = [
            PageLoginState {
                id: 2,
                selected: false,
                login_state: LoginState::Unknown,
            },
            PageLoginState {
                id: 7,
                selected: true,
                login_state: LoginState::LoggedOut,
            },
        ];

        assert_eq!(preferred_provider_page_id(&pages), Some(7));
    }

    #[test]
    fn marker_identifies_ask_bridge_chrome_without_profile_argument() {
        let command = r#"chrome.exe --type=browser --ask-bridge-instance"#;

        assert!(command_identifies_ask_chrome(
            command,
            r"C:\Users\Will\.config\ask-bridge\chrome-profile"
        ));
    }

    #[test]
    fn parses_legacy_and_json_chrome_process_records() {
        assert_eq!(
            parse_chrome_process_record("15864\r\n"),
            Some(ChromeProcessRecord {
                pid: 15864,
                browser_id: None,
            })
        );
        assert_eq!(
            parse_chrome_process_record(r#"{"pid":20728,"browser_id":"browser-123"}"#),
            Some(ChromeProcessRecord {
                pid: 20728,
                browser_id: Some("browser-123".to_string()),
            })
        );
    }

    #[test]
    fn extracts_browser_id_from_cdp_version_response() {
        let body = r#"{"Browser":"Chrome/149","webSocketDebuggerUrl":"ws://127.0.0.1:9223/devtools/browser/browser-123"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\nContent-Type:application/json\r\n\r\n{}",
            body.len(),
            body
        );

        assert_eq!(
            browser_id_from_version_response(&response),
            Some("browser-123".to_string())
        );
        assert!(http_response_is_complete(response.as_bytes()));
        assert!(!http_response_is_complete(
            &response.as_bytes()[..response.len() - 1]
        ));

        let non_success = response.replacen("200 OK", "404 Not Found", 1);
        assert_eq!(browser_id_from_version_response(&non_success), None);
        assert_eq!(browser_id_from_version_response(body), None);

        let foreign_body = body.replace("127.0.0.1:9223", "example.com:9223");
        let foreign_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{}",
            foreign_body.len(),
            foreign_body
        );
        assert_eq!(browser_id_from_version_response(&foreign_response), None);

        let overflowing_length = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{{}}",
            usize::MAX
        );
        assert!(!http_response_is_complete(overflowing_length.as_bytes()));
    }

    #[test]
    fn build_chrome_process_record_prefers_unique_listener_pid() {
        let listeners = vec!["20728".to_string()];
        assert_eq!(
            build_chrome_process_record(&listeners, Some("browser-123")),
            Some(ChromeProcessRecord {
                pid: 20728,
                browser_id: Some("browser-123".to_string()),
            })
        );
    }

    #[test]
    fn build_chrome_process_record_requires_unambiguous_identity() {
        assert_eq!(
            build_chrome_process_record(
                &["20728".to_string(), "30000".to_string()],
                Some("browser-123")
            ),
            None
        );
        assert_eq!(
            build_chrome_process_record(&["20728".to_string()], None),
            None
        );
    }

    #[test]
    fn chrome_record_matches_current_checks_browser_identity_and_scope() {
        let record = ChromeProcessRecord {
            pid: 20728,
            browser_id: Some("browser-123".to_string()),
        };
        let single = vec!["20728".to_string()];
        let multiple = vec!["20728".to_string(), "30000".to_string()];

        assert!(chrome_record_matches_current(
            Some(&record),
            Some("browser-123"),
            &single
        ));
        assert!(!chrome_record_matches_current(
            Some(&record),
            Some("browser-456"),
            &single
        ));
        assert!(!chrome_record_matches_current(
            Some(&record),
            Some("browser-123"),
            &multiple
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_netstat_parser_matches_exact_listening_port() {
        let output = concat!(
            "  TCP    127.0.0.1:9223    0.0.0.0:0    LISTENING    20728\r\n",
            "  TCP    127.0.0.1:92230   0.0.0.0:0    LISTENING    30000\r\n",
            "  TCP    [::1]:9223        [::]:0       LISTENING    20728\r\n",
            "  TCP    127.0.0.1:9223    127.0.0.1:50000 ESTABLISHED 40000\r\n",
            "  UDP    127.0.0.1:9223    *:*                       50000\r\n"
        );

        assert_eq!(
            parse_windows_netstat_listener_pids(output, 9223),
            vec!["20728".to_string()]
        );
    }

    #[test]
    fn finds_ask_owner_pids_and_deduplicates_results() {
        let listeners = vec![
            "30000".to_string(),
            "20728".to_string(),
            "20728".to_string(),
        ];
        let commands = std::collections::HashMap::from([
            ("20728", "chrome.exe --type=utility"),
            ("30000", "chrome.exe --type=gpu-process"),
            (
                "18000",
                "chrome.exe --remote-debugging-port=9223 --ask-bridge-instance",
            ),
            (
                "15000",
                "chrome.exe --user-data-dir=C:\\Users\\Chris\\.config\\ask-bridge\\chrome-profile",
            ),
        ]);
        let parents = std::collections::HashMap::from([
            ("20728", "18000"),
            ("30000", "18000"),
            ("18000", "1"),
            ("15000", "1"),
        ]);

        let ask_pids = find_ask_chrome_owner_pids_with(
            &listeners,
            r"C:\Users\Chris\.config\ask-bridge\chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(ask_pids, vec!["18000".to_string()]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn parses_wmic_value_after_blank_lines() {
        let output = "CommandLine\r\n\r\n  chrome.exe --remote-debugging-port=9223  \r\n\r\n";

        assert_eq!(
            parse_wmic_column_value(output),
            Some("chrome.exe --remote-debugging-port=9223".to_string())
        );
    }

    #[test]
    fn finds_ask_chrome_owner_in_parent_process_chain() {
        let commands = std::collections::HashMap::from([
            ("100", "chrome.exe --type=utility"),
            (
                "50",
                "chrome.exe --remote-debugging-port=9223 --ask-bridge-instance",
            ),
        ]);
        let parents = std::collections::HashMap::from([("100", "50"), ("50", "1")]);

        let owner = find_ask_chrome_owner_pid_with(
            "100",
            "/tmp/ask-bridge/chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(owner, Some("50".to_string()));
    }

    #[test]
    fn rejects_process_chain_without_profile_or_marker() {
        let commands = std::collections::HashMap::from([
            ("100", "chrome.exe --type=utility"),
            ("50", "chrome.exe --remote-debugging-port=9223"),
        ]);
        let parents = std::collections::HashMap::from([("100", "50"), ("50", "1")]);

        let owner = find_ask_chrome_owner_pid_with(
            "100",
            "/tmp/ask-bridge/chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(owner, None);
    }

    #[test]
    fn gemini_positive_login_gate_and_auth_failure_receipt() {
        let missing_account = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };
        assert_eq!(missing_account.state(Provider::Gemini), LoginState::Unknown);

        let missing_composer = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: false,
            composer: false,
            stable: true,
        };
        assert_eq!(
            missing_composer.state(Provider::Gemini),
            LoginState::Unknown
        );

        let unstable = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: false,
        };
        assert_eq!(unstable.state(Provider::Gemini), LoginState::Unknown);

        let positive = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };
        assert_eq!(positive.state(Provider::Gemini), LoginState::LoggedIn);

        let root = make_test_dir("gemini_auth_failed_receipt");
        let path = root.join("receipt.json");
        write_private_json(
            &path,
            &SessionReceipt::new_for_provider(Provider::Gemini, 1, 128, ExpectedOutputType::Image),
        )
        .unwrap();
        record_auth_failed(&path, GEMINI_AUTH_FAILURE_CODE).unwrap();
        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(receipt.provider.as_deref(), Some("gemini"));
        assert_eq!(receipt.failure_stage.as_deref(), Some("auth"));
        assert_eq!(
            receipt.failure_code.as_deref(),
            Some(GEMINI_AUTH_FAILURE_CODE)
        );
        assert_eq!(
            receipt.attachment_verification,
            AttachmentVerification::Pending
        );
        assert_eq!(receipt.prompt_submission, PromptSubmission::NotStarted);
        assert_eq!(receipt.response_completion, ResponseCompletion::Pending);
        assert_eq!(receipt.downloaded_image_count, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chatgpt_auth_failure_receipt_records_the_provider_specific_failure_code() {
        let root = make_test_dir("chatgpt_auth_failed_receipt");
        let path = root.join("receipt.json");
        write_private_json(
            &path,
            &SessionReceipt::new_for_provider(Provider::ChatGpt, 1, 128, ExpectedOutputType::Image),
        )
        .unwrap();
        record_auth_failed(&path, CHATGPT_AUTH_FAILURE_CODE).unwrap();
        let receipt = read_session_receipt(&path).unwrap();
        assert_eq!(receipt.provider.as_deref(), Some("chatgpt"));
        assert_eq!(receipt.failure_stage.as_deref(), Some("auth"));
        assert_eq!(
            receipt.failure_code.as_deref(),
            Some(CHATGPT_AUTH_FAILURE_CODE)
        );
        assert_eq!(
            receipt.attachment_verification,
            AttachmentVerification::Pending
        );
        assert_eq!(receipt.prompt_submission, PromptSubmission::NotStarted);
        assert_eq!(receipt.response_completion, ResponseCompletion::Pending);
        assert_eq!(receipt.downloaded_image_count, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gemini_upload_and_download_contracts_forbid_legacy_fallbacks() {
        assert_eq!(
            document_upload_policy(Provider::Gemini),
            DocumentUploadPolicy::NativeOnly
        );
        assert_eq!(
            document_upload_policy(Provider::Claude),
            DocumentUploadPolicy::NativeThenDataTransferFallback
        );
        let upload_src = shipped_function_source("upload_attachments_to_provider");
        assert!(
            !upload_src.contains("Provider::Gemini => {\n                run_native_then_fallback")
        );
        let download_src = shipped_function_source("download_images_from_latest_message");
        assert!(download_src.contains("if provider == Provider::Gemini"));
        assert!(download_src.contains("download_gemini_images"));
        let gemini_dl_js = include_str!("gemini_download.js");
        assert!(gemini_dl_js.contains("generated-image img, single-image img"));
        assert!(gemini_dl_js.contains("targetUrl"));
        assert!(gemini_dl_js.contains("[301, 302, 303, 307, 308]"));
        assert!(gemini_dl_js.contains("isPrivateOrLoopbackIp"));
    }

    #[test]
    fn gemini_mode_menu_selection_and_receipt_contracts() {
        const {
            assert!(GEMINI_LIVE_PHASE0B_VERIFIED);
        }
        let unverified_caps = capabilities_value_with_gemini_verified(false);
        let unverified_advertised = unverified_caps["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(!unverified_advertised.contains(&VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY));
        assert!(
            unverified_caps
                .get("verified_gemini_image_workflow_v1")
                .is_none()
        );

        let capabilities = capabilities_value();
        let verified_advertised = capabilities["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(verified_advertised.contains(&VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY));
        assert_eq!(
            capabilities["verified_gemini_image_workflow_v1"]["model_selection_contract"].as_str(),
            Some("gemini_mode_menu_v1")
        );
        assert_eq!(
            capabilities["verified_gemini_image_workflow_v1"]["model_selection_evidence"].as_str(),
            Some("gemini_menu_checked_v1")
        );

        let switch_src = shipped_function_source("switch_model");
        let gemini_selector_js = include_str!("gemini_model_selector.js");
        assert!(switch_src.contains("gemini_model_selector.js"));
        assert!(gemini_selector_js.contains("matches.length > 1"));
        assert!(gemini_selector_js.contains("isGeminiModeItemLockedOrDisabled"));
        assert!(gemini_selector_js.contains("success:gemini_mode_menu_v1"));
        assert!(!gemini_selector_js.contains("flashlite"));

        let root = make_test_dir("gemini_model_receipt");
        let ok_path = root.join("ok.json");
        write_private_json(
            &ok_path,
            &SessionReceipt::new_for_provider(Provider::Gemini, 1, 64, ExpectedOutputType::Image),
        )
        .unwrap();
        record_model_selection_verified(
            &ok_path,
            ModelSelectionOutcome {
                contract: ModelSelectionContract::GeminiModeMenuV1,
                evidence: ModelSelectionEvidence::GeminiMenuCheckedV1,
                direct_semantic_count: None,
                position_count: None,
            },
        )
        .unwrap();
        let ok_receipt = read_session_receipt(&ok_path).unwrap();
        assert_eq!(ok_receipt.model_selection, ModelSelection::Verified);
        assert_eq!(
            ok_receipt.model_selection_contract,
            Some(ModelSelectionContract::GeminiModeMenuV1)
        );
        assert_eq!(
            ok_receipt.model_selection_evidence,
            Some(ModelSelectionEvidence::GeminiMenuCheckedV1)
        );
        assert_eq!(ok_receipt.model_selection_direct_semantic_count, None);
        assert_eq!(ok_receipt.model_selection_position_count, None);

        let fail_path = root.join("fail.json");
        write_private_json(
            &fail_path,
            &SessionReceipt::new_for_provider(Provider::Gemini, 1, 64, ExpectedOutputType::Image),
        )
        .unwrap();
        record_model_selection_failed_for_provider(&fail_path, Provider::Gemini).unwrap();
        let fail_receipt = read_session_receipt(&fail_path).unwrap();
        assert_eq!(fail_receipt.model_selection, ModelSelection::Failed);
        assert_eq!(
            fail_receipt.failure_stage.as_deref(),
            Some("model_selection")
        );
        assert_eq!(
            fail_receipt.failure_code.as_deref(),
            Some(GEMINI_MODEL_SELECTION_FAILURE_CODE)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_receipt_scopes_capabilities_and_preserves_claude_provider() {
        let claude =
            SessionReceipt::new_for_provider(Provider::Claude, 0, 0, ExpectedOutputType::Text);
        assert_eq!(claude.provider.as_deref(), Some("claude"));
        assert!(
            !claude
                .capabilities
                .contains(&VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY.to_string())
        );
        assert!(
            !claude
                .capabilities
                .contains(&VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY.to_string())
        );

        let gemini_unverified = SessionReceipt::new_for_provider_with_gemini_verified(
            Provider::Gemini,
            2,
            256,
            ExpectedOutputType::Image,
            false,
        );
        assert_eq!(gemini_unverified.provider.as_deref(), Some("gemini"));
        assert!(
            !gemini_unverified
                .capabilities
                .contains(&VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY.to_string())
        );

        let gemini_verified =
            SessionReceipt::new_for_provider(Provider::Gemini, 2, 256, ExpectedOutputType::Image);
        assert!(
            gemini_verified
                .capabilities
                .contains(&VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY.to_string())
        );
        assert!(
            !gemini_verified
                .capabilities
                .contains(&VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY.to_string())
        );
        assert!(
            !gemini_verified
                .capabilities
                .contains(&VERIFIED_MODEL_SELECTION_V5_CAPABILITY.to_string())
        );
        assert!(
            !gemini_verified
                .capabilities
                .contains(&BACKGROUND_LAUNCH_ISOLATION_CAPABILITY.to_string())
        );
        assert!(
            !gemini_verified
                .capabilities
                .contains(&BACKGROUND_LOGIN_LAUNCH_CAPABILITY.to_string())
        );

        let chatgpt =
            SessionReceipt::new_for_provider(Provider::ChatGpt, 1, 128, ExpectedOutputType::Text);
        assert_eq!(chatgpt.provider.as_deref(), Some("chatgpt"));
        assert!(
            chatgpt
                .capabilities
                .contains(&VERIFIED_TEXT_RESPONSE_BACKEND_CAPABILITY.to_string())
        );
    }

    #[test]
    fn gemini_download_fails_closed_without_verified_identity_and_text_script_is_clipboard_free() {
        let missing_identity = download_gemini_images("missing-config.json", None, None, false);
        assert!(missing_identity.is_err());

        let baseline = ResponseBaseline {
            initial_user_count: 1,
            initial_assistant_count: 1,
            ownership_token: "tok-123".to_string(),
        };
        let identity = VerifiedResponseIdentity {
            conversation_id: "conversation:conv-1".to_string(),
            turn_id: "resp-1".to_string(),
            artifact_ids: vec![],
            user_count: 2,
            assistant_count: 2,
            dom_signature: "100:abc".to_string(),
            image_candidates: vec![],
        };
        let empty_candidates_download = download_gemini_images(
            "missing-config.json",
            Some("/tmp/unused"),
            Some((&baseline, &identity)),
            false,
        );
        assert!(matches!(
            empty_candidates_download,
            Err(ImageDownloadError::ResponseIdentityChanged)
        ));
        let md_script = build_verified_gemini_markdown_script(&baseline, &identity).unwrap();
        assert!(md_script.contains("geminiElementToMarkdown"));
        assert!(md_script.contains("domSignature"));
        assert!(md_script.contains("verifySnapshot"));

        let ask_src = shipped_function_source("run_cli");
        assert!(ask_src.contains("extract_verified_gemini_markdown"));
    }

    #[test]
    fn gemini_response_completion_requires_non_empty_turn_identity_while_chatgpt_preserves_legacy()
    {
        let mut gemini = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Image,
            0,
            0,
        );
        let mut empty_identity = response_probe(1, false, 1, "gemini-img-sig");
        empty_identity.url = "https://gemini.google.com/app/abc123".to_string();
        empty_identity.conversation_id = "conversation:abc123".to_string();
        empty_identity.turn_id = String::new();
        empty_identity.artifact_ids = vec![];
        for _ in 0..4 {
            assert_eq!(
                gemini.observe(empty_identity.clone()),
                ResponseTrackerDecision::Pending
            );
        }

        let mut with_identity = empty_identity.clone();
        with_identity.turn_id = "resp-1".to_string();
        with_identity.image_candidates = vec![VerifiedImageCandidate {
            artifact_id: "img-artifact-1".to_string(),
            src: "https://lh3.googleusercontent.com/generated.png".to_string(),
            natural_width: 1024,
            natural_height: 1024,
        }];
        assert_eq!(
            gemini.observe(with_identity.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            gemini.observe(with_identity.clone()),
            ResponseTrackerDecision::Pending
        );
        let completed = gemini.observe(with_identity);
        assert!(matches!(completed, ResponseTrackerDecision::Completed(_)));
        if let ResponseTrackerDecision::Completed(id) = completed {
            assert_eq!(id.image_candidates.len(), 1);
            assert_eq!(id.image_candidates[0].artifact_id, "img-artifact-1");
        }

        // Changing candidate image across stable ticks fails closed as ResponseIdentityChanged.
        let mut drift_tracker = ResponseCompletionTracker::new_for_provider(
            Provider::Gemini,
            ExpectedOutputType::Image,
            0,
            0,
        );
        let mut tick1 = response_probe(1, false, 1, "gemini-img-sig");
        tick1.url = "https://gemini.google.com/app/abc123".to_string();
        tick1.conversation_id = "conversation:abc123".to_string();
        tick1.turn_id = "resp-1".to_string();
        tick1.image_candidates = vec![VerifiedImageCandidate {
            artifact_id: "img-1".to_string(),
            src: "https://lh3.googleusercontent.com/first.png".to_string(),
            natural_width: 1024,
            natural_height: 1024,
        }];
        assert_eq!(
            drift_tracker.observe(tick1.clone()),
            ResponseTrackerDecision::Pending
        );
        tick1.image_candidates[0].src = "https://lh3.googleusercontent.com/second.png".to_string();
        assert_eq!(
            drift_tracker.observe(tick1),
            ResponseTrackerDecision::Unknown(ResponseFailureCode::ResponseIdentityChanged)
        );

        let mut chatgpt = ResponseCompletionTracker::new_for_provider(
            Provider::ChatGpt,
            ExpectedOutputType::Image,
            0,
            0,
        );
        let mut chatgpt_empty_id = response_probe(1, false, 1, "cgpt-img-sig");
        chatgpt_empty_id.turn_id = String::new();
        chatgpt_empty_id.artifact_ids = vec![];
        assert_eq!(
            chatgpt.observe(chatgpt_empty_id.clone()),
            ResponseTrackerDecision::Pending
        );
        assert_eq!(
            chatgpt.observe(chatgpt_empty_id.clone()),
            ResponseTrackerDecision::Pending
        );
        assert!(matches!(
            chatgpt.observe(chatgpt_empty_id),
            ResponseTrackerDecision::Completed(_)
        ));
    }

    #[test]
    fn atomic_text_output_rejects_empty_and_persists_non_empty() {
        let root = make_test_dir("atomic_text_out");
        let out_path = root.join("nested").join("result.md");
        assert!(atomic_write_text_output(&out_path, "   \n").is_err());
        assert!(!out_path.exists());

        atomic_write_text_output(&out_path, "# Hello Gemini\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&out_path).unwrap(),
            "# Hello Gemini\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chrome_instance_flock_blocks_close_when_shared_holder_active() {
        let root = make_test_dir("chrome_instance_flock");
        let lock_path = root.join("leases").join("chrome-instance.flock");
        let shared = acquire_chrome_instance_shared_lock_at(&lock_path).unwrap();
        let second_shared = acquire_chrome_instance_shared_lock_at(&lock_path).unwrap();
        assert!(
            try_acquire_chrome_instance_exclusive_lock_at(&lock_path)
                .unwrap()
                .is_none()
        );
        drop(shared);
        assert!(
            try_acquire_chrome_instance_exclusive_lock_at(&lock_path)
                .unwrap()
                .is_none()
        );
        drop(second_shared);
        let exclusive = try_acquire_chrome_instance_exclusive_lock_at(&lock_path)
            .unwrap()
            .expect("exclusive lock should succeed once all shared holders drop");
        drop(exclusive);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn gemini_download_output(exit_code: i32, stdout: &str) -> std::process::Output {
        let mut output = Command::new("sh")
            .arg("-c")
            .arg(format!("exit {exit_code}"))
            .output()
            .unwrap();
        output.stdout = stdout.as_bytes().to_vec();
        output.stderr = b"test diagnostic".to_vec();
        output
    }

    #[test]
    fn gemini_full_size_capabilities_are_locked_and_verified_only() {
        let unverified = capabilities_value_with_gemini_verified(false);
        assert!(
            !unverified["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| {
                    value.as_str() == Some(VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY)
                })
        );
        assert!(
            unverified
                .get(VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY)
                .is_none()
        );

        let verified = capabilities_value();
        assert!(
            verified["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| {
                    value.as_str() == Some(VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY)
                })
        );
        assert_eq!(
            verified[VERIFIED_GEMINI_IMAGE_WORKFLOW_CAPABILITY],
            serde_json::json!({
                "provider": "gemini",
                "receipt_provider_field": "provider",
                "login_gate": "positive_logged_in_required",
                "upload_mechanism": "two_phase_target_locked_cdp_native",
                "mixed_attachment_upload": VERIFIED_MIXED_ATTACHMENT_CAPABILITY,
                "prompt_submission_outcome": VERIFIED_PROMPT_SUBMISSION_OUTCOME_CAPABILITY,
                "image_download_contract": "allowlisted_https_or_cdp_cached_zero_untrusted_redirect",
                "text_completion_gate": "verified_output_flush_before_completed",
                "model_selection_contract": "gemini_mode_menu_v1",
                "model_selection_evidence": "gemini_menu_checked_v1",
                "shared_chrome_close_coordination": "chrome_instance_flock_v1"
            })
        );
        assert_eq!(
            verified[VERIFIED_GEMINI_FULL_SIZE_IMAGE_DOWNLOAD_CAPABILITY],
            serde_json::json!({
                "provider": "gemini",
                "mechanism": "cdp_browser_allow_and_name_isolated_temp",
                "button_scope": "verified_turn_unique_generated_image_container",
                "event_correlation": "owned_frame_and_guid",
                "extension_policy": "magic_bytes_sniffing",
                "post_download_reverify": true,
                "fallback_policy": "verified_preview_with_provenance",
                "receipt_fields": ["image_download_source"]
            })
        );
    }

    #[test]
    fn interpret_gemini_download_output_accepts_legacy_and_source_closed_set() {
        let (files, source) = interpret_gemini_download_output(
            &gemini_download_output(0, r#"{"ok":true,"count":1,"files":["/tmp/generated.png"]}"#),
            false,
        )
        .unwrap();
        assert_eq!(files, vec!["/tmp/generated.png".to_string()]);
        assert_eq!(source, None);

        let (_, source) = interpret_gemini_download_output(
            &gemini_download_output(0, r#"{"ok":true,"files":[],"download_source":null}"#),
            false,
        )
        .unwrap();
        assert_eq!(source, None);

        for (wire_value, expected) in [
            ("full_size_download", ImageDownloadSource::FullSizeDownload),
            ("preview_fallback", ImageDownloadSource::PreviewFallback),
        ] {
            let (_, source) = interpret_gemini_download_output(
                &gemini_download_output(
                    0,
                    &format!(r#"{{"ok":true,"files":[],"download_source":"{wire_value}"}}"#),
                ),
                false,
            )
            .unwrap();
            assert_eq!(source, Some(expected));
        }

        let invalid = interpret_gemini_download_output(
            &gemini_download_output(
                0,
                r#"{"ok":true,"files":[],"download_source":"server_guess"}"#,
            ),
            false,
        )
        .expect_err("unknown download_source must fail closed");
        assert!(matches!(
            invalid,
            ImageDownloadError::DownloadFailed(message)
                if message.contains("invalid download_source")
        ));

        let identity_changed =
            interpret_gemini_download_output(&gemini_download_output(2, r#"{"ok":false}"#), false)
                .expect_err("exit code 2 must remain an identity failure");
        assert!(matches!(
            identity_changed,
            ImageDownloadError::ResponseIdentityChanged
        ));
    }

    #[test]
    fn extract_gemini_full_size_fallback_diagnostics_filters_closed_allowlist() {
        let fallback_stdout = br#"{"ok":true,"files":["/tmp/a.png"],"download_source":"preview_fallback","fallback_reasons":["button_not_found","unknown_secret","button_not_found","click_no_download_event",123]}"#;
        assert_eq!(
            extract_gemini_full_size_fallback_diagnostics(fallback_stdout),
            vec![
                "ASK_BRIDGE_DIAGNOSTIC v1 code=gemini_full_size_button_not_found stage=image_download"
                    .to_string(),
                "ASK_BRIDGE_DIAGNOSTIC v1 code=gemini_full_size_click_no_download_event stage=image_download"
                    .to_string(),
            ]
        );

        let full_size_stdout = br#"{"ok":true,"files":["/tmp/a.png"],"download_source":"full_size_download","fallback_reasons":["button_not_found"]}"#;
        assert!(extract_gemini_full_size_fallback_diagnostics(full_size_stdout).is_empty());

        let legacy_stdout = br#"{"ok":true,"files":["/tmp/a.png"]}"#;
        assert!(extract_gemini_full_size_fallback_diagnostics(legacy_stdout).is_empty());
    }

    #[test]
    fn gemini_image_download_source_is_persisted_only_for_successful_nonempty_image_turns() {
        fn persist_outcome(
            label: &str,
            provider: Provider,
            expected_output_type: ExpectedOutputType,
            completion: ResponseCompletion,
            downloaded_image_count: usize,
            failure_code: Option<ResponseFailureCode>,
            source: Option<ImageDownloadSource>,
        ) -> SessionReceipt {
            let path = make_test_dir(label).join("receipt.json");
            write_private_json(
                &path,
                &SessionReceipt::new_for_provider(provider, 1, 128, expected_output_type),
            )
            .unwrap();
            record_session_receipt_event(&path, SessionReceiptEvent::AttachmentsVerified).unwrap();
            record_session_receipt_event(&path, SessionReceiptEvent::PromptIntentRecorded).unwrap();
            record_session_receipt_event(&path, SessionReceiptEvent::PromptSubmitted).unwrap();
            record_session_response_outcome_with_image_source(
                &path,
                completion,
                downloaded_image_count,
                failure_code,
                source,
            )
            .unwrap();
            read_session_receipt(&path).unwrap()
        }

        let gemini_full = persist_outcome(
            "gemini_full_size_receipt",
            Provider::Gemini,
            ExpectedOutputType::Image,
            ResponseCompletion::Completed,
            1,
            None,
            Some(ImageDownloadSource::FullSizeDownload),
        );
        assert_eq!(
            gemini_full.image_download_source,
            Some(ImageDownloadSource::FullSizeDownload)
        );

        let gemini_fallback = persist_outcome(
            "gemini_preview_receipt",
            Provider::Gemini,
            ExpectedOutputType::Image,
            ResponseCompletion::Completed,
            2,
            None,
            Some(ImageDownloadSource::PreviewFallback),
        );
        assert_eq!(
            gemini_fallback.image_download_source,
            Some(ImageDownloadSource::PreviewFallback)
        );

        let chatgpt = persist_outcome(
            "chatgpt_image_source_receipt",
            Provider::ChatGpt,
            ExpectedOutputType::Image,
            ResponseCompletion::Completed,
            1,
            None,
            Some(ImageDownloadSource::FullSizeDownload),
        );
        assert_eq!(chatgpt.image_download_source, None);

        let gemini_text = persist_outcome(
            "gemini_text_source_receipt",
            Provider::Gemini,
            ExpectedOutputType::Text,
            ResponseCompletion::Completed,
            1,
            None,
            Some(ImageDownloadSource::FullSizeDownload),
        );
        assert_eq!(gemini_text.image_download_source, None);

        let gemini_zero_images = persist_outcome(
            "gemini_zero_image_receipt",
            Provider::Gemini,
            ExpectedOutputType::Image,
            ResponseCompletion::Completed,
            0,
            None,
            Some(ImageDownloadSource::FullSizeDownload),
        );
        assert_eq!(gemini_zero_images.image_download_source, None);

        let gemini_failed = persist_outcome(
            "gemini_failed_image_receipt",
            Provider::Gemini,
            ExpectedOutputType::Image,
            ResponseCompletion::Unknown,
            0,
            Some(ResponseFailureCode::ImageDownloadFailed),
            Some(ImageDownloadSource::PreviewFallback),
        );
        assert_eq!(gemini_failed.image_download_source, None);
    }

    #[test]
    fn session_receipt_omits_absent_image_download_source_and_reads_legacy_json() {
        let receipt =
            SessionReceipt::new_for_provider(Provider::Gemini, 1, 128, ExpectedOutputType::Image);
        assert_eq!(receipt.image_download_source, None);
        let mut serialized = serde_json::to_value(&receipt).unwrap();
        assert!(serialized.get("image_download_source").is_none());

        let round_trip: SessionReceipt = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(round_trip.image_download_source, None);

        serialized["image_download_source"] = Value::Null;
        let explicit_null: SessionReceipt = serde_json::from_value(serialized).unwrap();
        assert_eq!(explicit_null.image_download_source, None);

        let mut legacy = serde_json::to_value(&receipt).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("image_download_source");
        let legacy_round_trip: SessionReceipt = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy_round_trip.image_download_source, None);
    }
}

fn read_clipboard() -> Result<String, String> {
    let output = Command::new("pbpaste")
        .output()
        .map_err(|e| format!("Failed to run pbpaste: {}", e))?;

    if !output.status.success() {
        return Err(format!("pbpaste exited with status: {}", output.status));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn write_clipboard(content: &str) -> Result<(), String> {
    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run pbcopy: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write clipboard content: {}", e))?;
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed to wait for pbcopy: {}", e))?;

    if !status.success() {
        return Err(format!("pbcopy exited with status: {}", status));
    }

    Ok(())
}

fn click_latest_copy_button(config_path: &str, provider: Provider) -> Result<(), String> {
    let selector_options = serde_json::json!({
        "assistantSelector": provider.latest_response_selector(),
        "userSelector": provider.user_selector(),
    });
    let script = format!(
        "() => ({})({})",
        include_str!("chatgpt_copy_button_selector.js"),
        selector_options
    );
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": script
        }),
    )?;

    let parsed = parse_script_result(&res)?;
    if parsed["ok"].as_bool().unwrap_or(false) {
        Ok(())
    } else {
        Err(parsed["reason"]
            .as_str()
            .unwrap_or("Failed to click copy response button")
            .to_string())
    }
}

fn wait_for_page_load(config_path: &str, provider: Provider, verbose: bool) -> Result<(), String> {
    if verbose {
        println!("Waiting for page readyState...");
    }

    // Phase 1: Wait for readyState complete or interactive
    let mut ready = false;
    for _ in 0..90 {
        let ready_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => document.readyState === 'complete' || document.readyState === 'interactive'"
            }),
        );

        if ready_res
            .and_then(|res| parse_script_result(&res))
            .map(|parsed| parsed.as_bool().unwrap_or(false))
            .unwrap_or(false)
        {
            ready = true;
            break;
        }

        thread::sleep(Duration::from_millis(500));
    }

    if !ready {
        return Err("Timeout waiting for page readyState to be loaded".to_string());
    }

    if verbose {
        println!("Waiting for {} page elements...", provider.display_name());
    }

    // Phase 2: Wait for key provider elements to render.
    for _ in 0..60 {
        let element_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": provider.ready_check_js()
            }),
        );

        if element_res
            .and_then(|res| parse_script_result(&res))
            .map(|parsed| parsed.as_bool().unwrap_or(false))
            .unwrap_or(false)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }

    if verbose {
        println!(
            "Warning: Timeout waiting for {} page elements. Proceeding anyway...",
            provider.display_name()
        );
    }
    Ok(())
}

fn open_url_tab(
    config_path: &str,
    provider: Provider,
    url: &str,
    background_tab: bool,
    verbose: bool,
) -> Result<(), String> {
    if verbose {
        println!("Opening URL: {}", url);
    }

    let list_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
    let text = list_res
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| format!("Invalid list_pages response structure: {:?}", list_res))?;

    let pages = parse_pages(text);
    if pages.len() == 1
        && (pages[0].url == "about:blank"
            || pages[0].url.contains("new-tab-page")
            || pages[0].url.contains("chrome://welcome"))
    {
        call_mcp_tool(
            config_path,
            "navigate_page",
            serde_json::json!({
                "url": url
            }),
        )?;
    } else {
        call_mcp_tool(
            config_path,
            "new_page",
            serde_json::json!({
                "url": url,
                "background": background_tab
            }),
        )?;
    }

    for _ in 0..20 {
        let refreshed_pages_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
        let refreshed_text = refreshed_pages_res
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|obj| obj.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                format!(
                    "Invalid refreshed list_pages response structure: {:?}",
                    refreshed_pages_res
                )
            })?;

        let refreshed_pages = parse_pages(refreshed_text);
        if let Some(page) = refreshed_pages.iter().find(|page| page.url == url) {
            call_mcp_tool(
                config_path,
                "select_page",
                serde_json::json!({
                    "pageId": page.id,
                    "bringToFront": !background_tab
                }),
            )?;

            for stale_page in refreshed_pages.iter().filter(|p| p.id != page.id) {
                let _ = call_mcp_tool(
                    config_path,
                    "close_page",
                    serde_json::json!({
                        "pageId": stale_page.id
                    }),
                );
            }

            let page_provider = Provider::from_url(url).unwrap_or(provider);
            return wait_for_page_load(config_path, page_provider, verbose);
        }

        thread::sleep(Duration::from_millis(250));
    }

    let page_provider = Provider::from_url(url).unwrap_or(provider);
    wait_for_page_load(config_path, page_provider, verbose)
}

fn copy_latest_markdown(config_path: &str, provider: Provider) -> Result<String, String> {
    match copy_latest_markdown_via_clipboard(config_path, provider) {
        Ok(content) => Ok(content),
        Err(_) => scrape_latest_markdown_from_dom(config_path, provider),
    }
}

fn copy_latest_markdown_via_clipboard(
    config_path: &str,
    provider: Provider,
) -> Result<String, String> {
    let clipboard_before = read_clipboard().unwrap_or_default();
    let sentinel = format!("__ASK_CHATGPT_COPY_PENDING_{}__", std::process::id());
    write_clipboard(&sentinel)?;

    // Click the copy button, retrying if the message or button is not found yet (due to asynchronous rendering of Single Page App)
    let mut click_err = None;
    for _ in 0..30 {
        match click_latest_copy_button(config_path, provider) {
            Ok(_) => {
                click_err = None;
                break;
            }
            Err(e) => {
                click_err = Some(e);
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    if let Some(err) = click_err {
        // Restore clipboard before returning error
        let _ = write_clipboard(&clipboard_before);
        return Err(format!("Error copying latest response Markdown: {}", err));
    }

    let mut copied_content = None;
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        match read_clipboard() {
            Ok(content) if !content.trim().is_empty() && content != sentinel => {
                copied_content = Some(content);
                break;
            }
            _ => {}
        }
    }

    // Always restore the original clipboard
    let _ = write_clipboard(&clipboard_before);

    let content = copied_content
        .ok_or_else(|| "Timed out waiting for clipboard content after clicking copy".to_string())?;

    // Create a temporary file path
    let temp_path = std::env::temp_dir().join(format!("ask_chatgpt_{}.md", std::process::id()));

    // Write the copied content immediately to the temporary file
    std::fs::write(&temp_path, &content)
        .map_err(|e| format!("Failed to write to temporary file: {}", e))?;

    // Read the content back from the temporary file to output to the terminal
    let verified_content = std::fs::read_to_string(&temp_path)
        .map_err(|e| format!("Failed to read from temporary file: {}", e))?;

    // Clean up temporary file
    let _ = std::fs::remove_file(&temp_path);

    Ok(verified_content)
}

fn scrape_latest_markdown_from_dom(
    config_path: &str,
    provider: Provider,
) -> Result<String, String> {
    let latest_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let content_selector = serde_json::to_string(provider.response_content_selector())
        .map_err(|e| format!("Failed to serialize response content selector: {}", e))?;
    let inspect_js = r#"() => {
        const latestSelector = __LATEST_SELECTOR__;
        const contentSelector = __CONTENT_SELECTOR__;
        const messages = Array.from(document.querySelectorAll(latestSelector))
            .filter((el) => ((el.innerText || el.textContent || '').trim().length > 0));
        const latest = messages[messages.length - 1];
        if (!latest) return 'No assistant message found';
        const turn = contentSelector ? (latest.querySelector(contentSelector) || latest) : latest;
        
        const elementToMarkdown = (element) => {
            let markdown = '';
            const processedSrcs = new Set();
            const walk = (node) => {
                if (node.nodeType === Node.TEXT_NODE) {
                    markdown += node.textContent;
                    return;
                }
                if (node.nodeType !== Node.ELEMENT_NODE) return;

                const tag = node.tagName.toLowerCase();
                
                const classText = Array.from(node.classList || []).join(' ');
                if (node.classList.contains('sr-only') ||
                    /screen-reader|visually-hidden|cdk-visually-hidden/.test(classText) ||
                    tag === 'button' || tag === 'style' || tag === 'script') {
                    return;
                }

                // Code blocks
                if (tag === 'pre') {
                    const codeEl = node.querySelector('code');
                    const langClass = codeEl ? Array.from(codeEl.classList).find(c => c.startsWith('language-')) : '';
                    const lang = langClass ? langClass.replace('language-', '') : '';
                    const codeText = codeEl ? codeEl.textContent : node.textContent;
                    markdown += '\n```' + lang + '\n' + codeText + '\n```\n';
                    return;
                }

                // Inline code
                if (tag === 'code') {
                    if (!node.closest('pre')) {
                        markdown += '`' + node.textContent + '`';
                        return;
                    }
                }

                // Bold
                if (tag === 'strong' || tag === 'b') {
                    markdown += '**';
                    for (const child of node.childNodes) walk(child);
                    markdown += '**';
                    return;
                }

                // Italics
                if (tag === 'em' || tag === 'i') {
                    markdown += '*';
                    for (const child of node.childNodes) walk(child);
                    markdown += '*';
                    return;
                }

                // Links
                if (tag === 'a') {
                    const href = node.getAttribute('href') || '';
                    const text = node.textContent || '';
                    if (href && text) {
                        markdown += '[' + text + '](' + href + ')';
                        return;
                    }
                }

                // Paragraphs, headers, list items
                if (tag === 'p') markdown += '\n';
                if (tag === 'br') markdown += '\n';
                if (tag === 'h1') markdown += '\n# ';
                if (tag === 'h2') markdown += '\n## ';
                if (tag === 'h3') markdown += '\n### ';
                if (tag === 'h4') markdown += '\n#### ';
                if (tag === 'h5') markdown += '\n##### ';
                if (tag === 'h6') markdown += '\n###### ';
                if (tag === 'li') markdown += '\n* ';

                // Images
                if (tag === 'img') {
                    const src = node.getAttribute('src') || '';
                    const alt = node.getAttribute('alt') || 'image';
                    if (src && !src.includes('avatar') && !src.includes('profile')) {
                        if (processedSrcs.has(src)) return;
                        processedSrcs.add(src);
                        markdown += '\n![' + alt + '](' + src + ')\n';
                        return;
                    }
                }

                for (const child of node.childNodes) {
                    walk(child);
                }

                if (['p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'li'].includes(tag)) {
                    markdown += '\n';
                }
            };

            walk(element);
            return markdown.trim().replace(/\n{3,}/g, '\n\n');
        };
        
        return elementToMarkdown(turn);
    }"#
    .replace("__LATEST_SELECTOR__", &latest_selector)
    .replace("__CONTENT_SELECTOR__", &content_selector);

    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": inspect_js
        }),
    )?;

    let val = parse_script_result(&res)?;
    let content = val
        .as_str()
        .ok_or_else(|| "DOM scraper returned non-string result".to_string())?
        .to_string();

    if content == "No assistant message found" {
        return Err(format!(
            "No assistant message found on {} page",
            provider.display_name()
        ));
    }

    Ok(content)
}

fn download_gemini_images(
    config_path: &str,
    image_output: Option<&str>,
    verified_response: Option<(&ResponseBaseline, &VerifiedResponseIdentity)>,
    verbose: bool,
) -> Result<(usize, Option<ImageDownloadSource>), ImageDownloadError> {
    let Some((baseline, identity)) = verified_response else {
        return Err(ImageDownloadError::DownloadFailed(
            "Gemini image download requires a verified completed turn identity".to_string(),
        ));
    };
    if identity.turn_id.trim().is_empty()
        || identity.conversation_id.trim().is_empty()
        || identity.image_candidates.is_empty()
    {
        return Err(ImageDownloadError::ResponseIdentityChanged);
    }

    let token = Uuid::new_v4().to_string();
    let token_json = serde_json::to_string(&token)
        .map_err(|_| ImageDownloadError::DownloadFailed("Download token failed".to_string()))?;
    let marker = format!(
        "() => {{ window.__ask_bridge_download_token = {}; return true; }}",
        token_json
    );
    call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": marker }),
    )
    .map_err(ImageDownloadError::DownloadFailed)?;

    let expected_identity = serde_json::json!({
        "ownership_token": baseline.ownership_token,
        "conversation_id": identity.conversation_id,
        "turn_id": identity.turn_id,
        "artifact_ids": identity.artifact_ids,
        "user_count": identity.user_count,
        "assistant_count": identity.assistant_count,
        "image_candidates": identity.image_candidates,
    });
    let expected_identity_json = serde_json::to_string(&expected_identity).map_err(|_| {
        ImageDownloadError::DownloadFailed(
            "Failed to serialize verified response identity".to_string(),
        )
    })?;
    let projection_raw_json = serde_json::to_string(include_str!("gemini_turn_projection.js"))
        .map_err(|_| {
            ImageDownloadError::DownloadFailed(
                "Failed to serialize Gemini turn projection helper".to_string(),
            )
        })?;
    let script = format!(
        "const __GEMINI_MIN_IMAGE_DIMENSION__ = {};\nconst __GEMINI_TURN_PROJECTION_RAW__ = {};\n{}",
        GENERATED_IMAGE_MIN_DIMENSION,
        projection_raw_json,
        include_str!("gemini_download.js")
    );

    let mut child = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(&token)
        .arg(image_output.unwrap_or(""))
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|_| {
            ImageDownloadError::DownloadFailed(
                "Gemini safe image downloader unavailable".to_string(),
            )
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(expected_identity_json.as_bytes())
            .map_err(|_| {
                ImageDownloadError::DownloadFailed(
                    "Failed to write verified response identity to downloader stdin".to_string(),
                )
            })?;
    }
    let output = child.wait_with_output().map_err(|_| {
        ImageDownloadError::DownloadFailed(
            "Gemini safe image downloader failed waiting for output".to_string(),
        )
    })?;

    let (files, image_download_source) = interpret_gemini_download_output(&output, verbose)?;
    for line in extract_gemini_full_size_fallback_diagnostics(&output.stdout) {
        eprintln!("{}", line);
    }
    for path in &files {
        println!("Downloaded and saved generated image to: {}", path);
    }
    Ok((files.len(), image_download_source))
}

fn download_images_from_latest_message(
    config_path: &str,
    provider: Provider,
    image_output: Option<&str>,
    verified_response: Option<(&ResponseBaseline, &VerifiedResponseIdentity)>,
    verbose: bool,
) -> Result<(usize, Option<ImageDownloadSource>), ImageDownloadError> {
    if provider == Provider::Gemini {
        return download_gemini_images(config_path, image_output, verified_response, verbose);
    }
    if verbose {
        println!("Checking for generated images in the latest assistant response...");
    }
    let latest_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let assistant_selector = serde_json::to_string(provider.assistant_selector())
        .map_err(|e| format!("Failed to serialize assistant selector: {}", e))?;
    let user_selector = serde_json::to_string(provider.user_selector())
        .map_err(|e| format!("Failed to serialize user selector: {}", e))?;
    let expected_identity = match verified_response {
        Some((baseline, identity)) => serde_json::json!({
            "ownership_token": baseline.ownership_token,
            "conversation_id": identity.conversation_id,
            "turn_id": identity.turn_id,
            "artifact_ids": identity.artifact_ids,
            "user_count": identity.user_count,
            "assistant_count": identity.assistant_count,
        }),
        None => Value::Null,
    };
    let expected_identity_json = serde_json::to_string(&expected_identity)
        .map_err(|_| "Failed to serialize verified response identity".to_string())?;
    let image_scan_js = r#"() => {
                window.__downloaded_images_status = "pending";
                window.__downloaded_images = null;
                (async () => {
                    try {
                        const latestSelector = __LATEST_SELECTOR__;
                        const assistantSelector = __ASSISTANT_SELECTOR__;
                        const userSelector = __USER_SELECTOR__;
                        const expectedIdentity = __EXPECTED_IDENTITY__;
                        const minimumImageDimension = __MINIMUM_IMAGE_DIMENSION__;
                        const stopSelectors = __STOP_SELECTORS__;
                        const isVisibleControl = (element) => {
                            if (!element) return false;
                            const style = window.getComputedStyle(element);
                            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                            const rect = element.getBoundingClientRect();
                            return rect.width > 0 && rect.height > 0;
                        };
__CANONICAL_TURN_GROUP_JS__
__TURN_IDENTITY_JS__
                        const conversationId = (() => {
                            const match = window.location.pathname.match(/^\/c\/([^/?#]+)/);
                            return match ? `conversation:${match[1]}` : `home:${window.location.origin}`;
                        })();
                        const responseState = () => {
                            const assistantGroups = turnGroups(expectedIdentity ? assistantSelector : latestSelector);
                            const userGroups = turnGroups(userSelector);
                            const latestGroup = assistantGroups[assistantGroups.length - 1] || null;
                            const contentNodes = latestGroup ? latestGroup.nodes : [];
                            const latestMessage = contentNodes[contentNodes.length - 1] || null;
                            if (!expectedIdentity) return { ok: true, contentNodes, latestMessage };
                            const identity = turnIdentity(latestGroup);
                            const generationControl = stopSelectors
                                .map((selector) => document.querySelector(selector))
                                .find(isVisibleControl);
                            const ok =
                                window.__ask_bridge_response_owner_v1 === expectedIdentity.ownership_token &&
                                conversationId === expectedIdentity.conversation_id &&
                                (!expectedIdentity.turn_id || identity.turnId === expectedIdentity.turn_id) &&
                                (expectedIdentity.artifact_ids.length === 0 ||
                                    JSON.stringify(identity.artifactIds) === JSON.stringify(expectedIdentity.artifact_ids)) &&
                                userGroups.length === expectedIdentity.user_count &&
                                assistantGroups.length === expectedIdentity.assistant_count &&
                                !generationControl;
                            return { ok, contentNodes, latestMessage };
                        };
                        const before = responseState();
                        if (!before.ok) {
                            window.__downloaded_images_status = "error: response_identity_changed";
                            return;
                        }
                        const contentNodes = before.contentNodes;
                        const latestMessage = before.latestMessage;
                        if (!latestMessage) {
                            window.__downloaded_images = [];
                            window.__downloaded_images_status = "success";
                            return;
                        }
                        
                        const imgs = [];
                        const seenElements = new Set();
                        for (const node of contentNodes) {
                            for (const img of Array.from(node.querySelectorAll('img'))) {
                                if (seenElements.has(img)) continue;
                                seenElements.add(img);
                                imgs.push(img);
                            }
                        }
                        const seenSrcs = new Set();
                        const candidateImgs = imgs.filter(img => {
                            const src = img.src || '';
                            if (src.includes('avatar') || src.includes('profile')) return false;
                            if (!img.complete || img.naturalWidth < minimumImageDimension || img.naturalHeight < minimumImageDimension) return false;
                            if (!src.startsWith('http') && !src.startsWith('blob:') && !src.startsWith('data:image/')) return false;
                            if (seenSrcs.has(src)) return false;
                            seenSrcs.add(src);
                            return true;
                        });

                        const imagesData = [];
                        let failedCount = 0;
                        for (let i = 0; i < candidateImgs.length; i++) {
                            const img = candidateImgs[i];
                            try {
                                let dataUrl = "";
                                if ((img.src || '').startsWith('data:image/')) {
                                    dataUrl = img.src;
                                } else {
                                    try {
                                        const response = await fetch(img.src);
                                        if (!response.ok) throw new Error('image_fetch_failed');
                                        const blob = await response.blob();
                                        if (!blob.type.startsWith('image/')) throw new Error('image_type_invalid');
                                        dataUrl = await new Promise((resolve, reject) => {
                                            const reader = new FileReader();
                                            reader.onloadend = () => resolve(reader.result);
                                            reader.onerror = reject;
                                            reader.readAsDataURL(blob);
                                        });
                                    } catch (fetchErr) {
                                        const canvas = document.createElement('canvas');
                                        canvas.width = img.naturalWidth || img.width || 512;
                                        canvas.height = img.naturalHeight || img.height || 512;
                                        const ctx = canvas.getContext('2d');
                                        ctx.drawImage(img, 0, 0);
                                        dataUrl = canvas.toDataURL('image/png');
                                    }
                                }

                                if (dataUrl && dataUrl.startsWith('data:image/')) {
                                    imagesData.push({
                                        index: i,
                                        dataUrl: dataUrl
                                    });
                                } else {
                                    failedCount += 1;
                                }
                            } catch (_) {
                                failedCount += 1;
                            }
                        }
                        const after = responseState();
                        if (!after.ok) {
                            window.__downloaded_images_status = "error: response_identity_changed";
                            return;
                        }
                        if (failedCount > 0) {
                            window.__downloaded_images_status = "error: image_download_failed";
                            return;
                        }
                        window.__downloaded_images = imagesData;
                        window.__downloaded_images_status = "success";
                    } catch (_) {
                        window.__downloaded_images_status = "error: image_download_failed";
                    }
                })();
                return { ok: true };
            }"#
    .replace("__LATEST_SELECTOR__", &latest_selector)
    .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
    .replace("__USER_SELECTOR__", &user_selector)
    .replace("__CANONICAL_TURN_GROUP_JS__", CANONICAL_TURN_GROUP_JS)
    .replace("__TURN_IDENTITY_JS__", TURN_IDENTITY_JS)
    .replace("__EXPECTED_IDENTITY__", &expected_identity_json)
    .replace("__STOP_SELECTORS__", provider.stop_button_selectors_json())
    .replace(
        "__MINIMUM_IMAGE_DIMENSION__",
        &GENERATED_IMAGE_MIN_DIMENSION.to_string(),
    );

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": image_scan_js
        }),
    )?;

    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed["ok"].as_bool().unwrap_or(false) {
        return Err(ImageDownloadError::DownloadFailed(
            "Failed to initiate image scanning script".to_string(),
        ));
    }

    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 150 {
        thread::sleep(Duration::from_millis(100));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__downloaded_images_status || 'pending'"
            }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|str_ref| str_ref.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return if status == "error: response_identity_changed" {
            Err(ImageDownloadError::ResponseIdentityChanged)
        } else {
            Err(ImageDownloadError::DownloadFailed(
                "Image scanning failed for the verified response".to_string(),
            ))
        };
    }

    if status == "pending" {
        return Err(ImageDownloadError::DownloadFailed(
            "Timed out waiting for images to download in browser".to_string(),
        ));
    }

    let get_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": r#"() => {
                const res = window.__downloaded_images || [];
                delete window.__downloaded_images;
                delete window.__downloaded_images_status;
                return res;
            }"#
        }),
    )?;

    let parsed = parse_script_result(&get_res)?;
    let images = match parsed.as_array() {
        Some(arr) => arr,
        None => {
            return Err(ImageDownloadError::DownloadFailed(
                "Image scanner returned an invalid result".to_string(),
            ));
        }
    };

    if images.is_empty() {
        if verbose {
            println!("No generated images found in the latest response.");
        }
        return Ok((0, None));
    }

    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let total = images.len();
    let mut saved_count = 0usize;
    for (idx, img) in images.iter().enumerate() {
        let data_url = img["dataUrl"]
            .as_str()
            .ok_or_else(|| "Downloaded image result was incomplete".to_string())?;
        let (header, base64_data) = data_url
            .split_once(',')
            .ok_or_else(|| "Downloaded image data was malformed".to_string())?;
        if !header.starts_with("data:image/") {
            return Err(ImageDownloadError::DownloadFailed(
                "Downloaded image data had an invalid media type".to_string(),
            ));
        }

        let ext = if header.contains("image/png") {
            "png"
        } else if header.contains("image/jpeg") || header.contains("image/jpg") {
            "jpg"
        } else if header.contains("image/webp") {
            "webp"
        } else {
            "png"
        };

        let decoded = general_purpose::STANDARD
            .decode(base64_data)
            .map_err(|e| format!("Failed to decode base64 data: {}", e))?;

        let file_path = match image_output {
            Some(output_str) => {
                let path = std::path::Path::new(output_str);
                let is_dir = path.is_dir()
                    || output_str.ends_with('/')
                    || output_str.ends_with('\\')
                    || path.extension().is_none();

                if is_dir {
                    std::fs::create_dir_all(path)
                        .map_err(|e| format!("Failed to create directory {:?}: {}", path, e))?;
                    path.join(format!("generated_{}_{}.{}", epoch, idx, ext))
                } else {
                    let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("Failed to create parent directory {:?}: {}", parent, e)
                        })?;
                    }
                    let file_stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| "Invalid file name".to_string())?;
                    let file_ext = path.extension().and_then(|e| e.to_str()).unwrap_or(ext);

                    if total <= 1 {
                        parent.join(format!("{}.{}", file_stem, file_ext))
                    } else {
                        parent.join(format!("{}_{}.{}", file_stem, idx + 1, file_ext))
                    }
                }
            }
            None => {
                std::fs::create_dir_all("target")
                    .map_err(|e| format!("Failed to create target/ directory: {}", e))?;
                std::path::PathBuf::from(format!("target/generated_{}_{}.{}", epoch, idx, ext))
            }
        };

        std::fs::write(&file_path, decoded)
            .map_err(|e| format!("Failed to write image file {:?}: {}", file_path, e))?;
        saved_count = saved_count.saturating_add(1);

        println!(
            "Downloaded and saved generated image to: {}",
            file_path.to_string_lossy()
        );
    }

    Ok((saved_count, None))
}

/// Display an image in the terminal using kitty's icat protocol.
/// Silently skips if kitty icat is not available.
fn display_image_in_terminal(image_path: &str) {
    let _ = Command::new("kitty").args(["icat", image_path]).status();
}

fn summarize_attachments(
    image_paths: &[String],
    file_paths: &[String],
) -> Result<AttachmentSummary, String> {
    let mut file_names = Vec::with_capacity(image_paths.len() + file_paths.len());
    let mut total_bytes = 0u64;
    for path in image_paths.iter().chain(file_paths.iter()) {
        let metadata = std::fs::metadata(path)
            .map_err(|_| "無法讀取其中一個附件；尚未開啟 provider 分頁".to_string())?;
        if !metadata.is_file() {
            return Err("附件必須是 regular file；尚未開啟 provider 分頁".to_string());
        }
        total_bytes = total_bytes
            .checked_add(metadata.len())
            .ok_or_else(|| "附件總大小超出可表示範圍".to_string())?;
        let file_name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "附件檔名不是有效 UTF-8".to_string())?;
        file_names.push(file_name.to_string());
    }
    Ok(AttachmentSummary {
        file_names,
        total_bytes,
    })
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct AttachmentProbe {
    expected_count: usize,
    observed_count: usize,
    missing_count: usize,
    unexpected_count: usize,
    uploading: bool,
    has_error: bool,
    complete: bool,
}

/// Typed expectations for a mixed (document + image) attachment upload.
///
/// Images in ChatGPT's composer do not expose their original filename in the
/// DOM, so the legacy exact-filename multiset verifier cannot confirm them.
/// This typed model separates document evidence (filename chip) from image
/// evidence (preview count delta relative to a baseline + non-zero natural
/// dimensions).
#[derive(Clone, Debug)]
pub(crate) struct AttachmentExpectations {
    document_names: Vec<String>,
    image_count: usize,
}

impl AttachmentExpectations {
    pub(crate) fn new(file_paths: &[String], image_paths: &[String]) -> Result<Self, String> {
        let mut document_names = Vec::with_capacity(file_paths.len());
        for path in file_paths {
            let name = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .ok_or_else(|| "附件檔名不是有效 UTF-8".to_string())?;
            document_names.push(name.to_string());
        }
        Ok(Self {
            document_names,
            image_count: image_paths.len(),
        })
    }
}

/// Typed DOM probe result for mixed attachment verification.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct TypedAttachmentProbe {
    pub(crate) document_count: usize,
    #[serde(default)]
    pub(crate) missing_documents: usize,
    #[serde(default)]
    pub(crate) unexpected_documents: usize,
    pub(crate) image_count: usize,
    pub(crate) image_loaded: bool,
    pub(crate) uploading: bool,
    pub(crate) provider_error: bool,
}

/// Sanitized receipt diagnostics for a typed attachment probe.  Contains only
/// count/enum-safe fields — no filenames, paths, DOM text or prompts.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct AttachmentProbeSummary {
    mode: &'static str,
    failure_stage: Option<String>,
    failure_reason: Option<String>,
    expected_documents: usize,
    observed_documents: usize,
    expected_images: usize,
    observed_images: usize,
    missing_documents: usize,
    unexpected_documents: usize,
    uploading: bool,
    provider_error: bool,
}

impl AttachmentProbeSummary {
    pub(crate) fn new(expectations: &AttachmentExpectations, probe: &TypedAttachmentProbe) -> Self {
        Self {
            mode: "typed_mixed_v1",
            failure_stage: None,
            failure_reason: None,
            expected_documents: expectations.document_names.len(),
            observed_documents: probe.document_count,
            expected_images: expectations.image_count,
            observed_images: probe.image_count,
            missing_documents: probe.missing_documents.max(
                expectations
                    .document_names
                    .len()
                    .saturating_sub(probe.document_count),
            ),
            unexpected_documents: probe.unexpected_documents.max(
                probe
                    .document_count
                    .saturating_sub(expectations.document_names.len()),
            ),
            uploading: probe.uploading,
            provider_error: probe.provider_error,
        }
    }

    fn with_failure(mut self, stage: &str, reason: &str) -> Self {
        self.failure_stage = Some(stage.to_string());
        self.failure_reason = Some(reason.to_string());
        self
    }
}

struct TypedAttachmentTracker {
    expected_documents: usize,
    expected_images: usize,
    stable_probes: usize,
}

impl TypedAttachmentTracker {
    fn new(expectations: &AttachmentExpectations) -> Self {
        Self {
            expected_documents: expectations.document_names.len(),
            expected_images: expectations.image_count,
            stable_probes: 0,
        }
    }

    fn observe(
        &mut self,
        probe: &TypedAttachmentProbe,
        _expectations: &AttachmentExpectations,
    ) -> Result<bool, String> {
        if probe.provider_error {
            return Err("provider_error".to_string());
        }
        if probe.uploading {
            self.stable_probes = 0;
            return Ok(false);
        }
        let docs_ok = probe.document_count == self.expected_documents
            && probe.missing_documents == 0
            && probe.unexpected_documents == 0;
        let images_ok = probe.image_count == self.expected_images
            && (self.expected_images == 0 || probe.image_loaded);
        if docs_ok && images_ok {
            self.stable_probes += 1;
            return Ok(self.stable_probes >= ATTACHMENT_REQUIRED_STABLE_PROBES);
        }
        self.stable_probes = 0;
        Ok(false)
    }
}

struct AttachmentVerificationTracker {
    expected_count: usize,
    stable_complete_probes: usize,
}

impl AttachmentVerificationTracker {
    fn new(expected_count: usize) -> Self {
        Self {
            expected_count,
            stable_complete_probes: 0,
        }
    }

    fn observe(&mut self, probe: AttachmentProbe) -> Result<bool, String> {
        if probe.expected_count != self.expected_count {
            return Err("附件 DOM probe 回報的預期數量不一致".to_string());
        }
        if probe.has_error {
            return Err(ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string());
        }
        let ready = probe.complete
            && !probe.uploading
            && probe.observed_count == self.expected_count
            && probe.missing_count == 0
            && probe.unexpected_count == 0;
        if !ready {
            self.stable_complete_probes = 0;
            return Ok(false);
        }
        self.stable_complete_probes += 1;
        Ok(self.stable_complete_probes >= ATTACHMENT_REQUIRED_STABLE_PROBES)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
struct AttachmentBaseline {
    document_counts: BTreeMap<String, usize>,
    #[serde(default)]
    unmatched_doc_count: usize,
    image_count: usize,
    #[serde(default)]
    image_srcs: Vec<String>,
}

fn build_attachment_baseline_script(
    provider: Provider,
    expected_document_names: &[String],
) -> Result<String, String> {
    let expected_names = serde_json::to_string(expected_document_names)
        .map_err(|_| "無法建立附件基線 probe".to_string())?;
    if provider == Provider::Gemini {
        return Ok(r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const module = undefined;
__GEMINI_ATTACHMENT_PROJECTION_JS__
        const owned = resolveGeminiComposerRoot(document, composerSelectors, isVisible);
        if (!owned) {
            return { document_counts: {}, unmatched_doc_count: 0, image_count: 0, image_srcs: [] };
        }
        const proj = projectGeminiAttachments(owned.root, expectedNames, {}, isVisible);
        return {
            document_counts: proj.documentCounts,
            unmatched_doc_count: proj.unmatchedDocCount,
            image_count: proj.imageSrcs.length,
            image_srcs: proj.imageSrcs,
        };
    }"#
        .replace("__EXPECTED_NAMES__", &expected_names)
        .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
        .replace(
            "__GEMINI_ATTACHMENT_PROJECTION_JS__",
            include_str!("gemini_attachment_projection.js"),
        ));
    }
    let attachment_class_selector = serde_json::to_string(if provider == Provider::ChatGpt {
        "[class*=\"group/composer-attachment\"]"
    } else {
        "[class*=\"attachment\"]"
    })
    .map_err(|_| "無法建立附件 class probe".to_string())?;
    Ok(r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const composer = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
        if (!composer) {
            return { document_counts: {}, unmatched_doc_count: 0, image_count: 0, image_srcs: [] };
        }
        const rawRoot = composer.closest('[data-testid*="composer"]') ||
            composer.closest('input-area-v2') ||
            composer.closest('form') ||
            composer.parentElement;
        const root = (rawRoot && rawRoot !== document.body && rawRoot !== document.documentElement) ? rawRoot : null;
        if (!root) {
            return { document_counts: {}, unmatched_doc_count: 0, image_count: 0, image_srcs: [] };
        }
        const docSelector = [
            '[class*="file-tile"]',
            '[data-testid*="file-chip"]',
            '[data-testid*="file-pill"]',
            '[data-testid*="file-preview"]',
            '[data-testid*="file-thumbnail"]',
            '[data-test-id*="file"]',
            'uploader-file-preview',
            'file-preview-chip',
            '[class*="file-chip"]',
            '[class*="file-pill"]',
            '[class*="file-preview"]',
            '[class*="file-thumbnail"]',
            __ATTACHMENT_CLASS_SELECTOR__
        ].join(',');
        const allTiles = Array.from(root.querySelectorAll(docSelector)).filter(isVisible);
        const docCandidates = allTiles.filter((t) =>
            !allTiles.some((o) => o !== t && t.contains(o))
        ).filter((l) => {
            const ariaLabel = (l.getAttribute('aria-label') || '').toLowerCase();
            return !ariaLabel.startsWith('移除') && !ariaLabel.startsWith('remove');
        });
        const textFor = (el) => [
            el.innerText, el.textContent,
            el.getAttribute('aria-label'), el.getAttribute('title')
        ].filter(Boolean).join(' ').trim();
        const matchesExpected = (text, name) => {
            if (text.includes(name)) return true;
            const dot = name.lastIndexOf('.');
            if (dot < 0) return false;
            const escape = (part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
            return new RegExp(escape(name.slice(0, dot)) + '\\((?:[1-9][0-9]*|[0-9]{8}-[0-9]{6})\\)' + escape(name.slice(dot))).test(text);
        };
        const isImageOnlyTile = (candidate) => {
            const text = textFor(candidate);
            const hasNonAvatarImage = Array.from(candidate.querySelectorAll('img') || []).some((img) => {
                const src = String(img.currentSrc || img.src || '');
                return !/avatar|profile/i.test(src);
            });
            if (!hasNonAvatarImage) return false;
            if (expectedNames.some((name) => matchesExpected(text, name))) return false;
            const extensions = Array.from(text.matchAll(/\.([a-z0-9]{1,8})\b/gi), (match) => match[0]);
            return extensions.length === 0 || extensions.every((extension) =>
                /^\.(?:png|jpe?g|webp|gif|bmp|avif|heic|heif|tiff?)$/i.test(extension)
            );
        };
        const document_counts = {};
        let unmatched_doc_count = 0;
        for (const candidate of docCandidates) {
            if (isImageOnlyTile(candidate)) continue;
            const text = textFor(candidate);
            const matches = expectedNames
                .filter((name) => text.includes(name))
                .sort((a, b) => b.length - a.length);
            if (matches.length > 0) {
                const name = matches[0];
                document_counts[name] = (document_counts[name] || 0) + 1;
            } else {
                unmatched_doc_count += 1;
            }
        }
        const imgContainerSelector = [
            '[data-testid*="attachment"]',
            '[data-testid*="file-"]',
            '[data-testid*="image"]',
            '[data-test-id*="file"]',
            '[class*="attachment"]',
            '[class*="file-"]',
            '[class*="preview"]',
            '[class*="thumbnail"]',
            'uploader-file-preview',
            'uploader-image-preview',
            'file-preview-chip',
            __ATTACHMENT_CLASS_SELECTOR__
        ].join(',');
        const scopedImgs = [];
        const seenImg = new Set();
        for (const container of Array.from(root.querySelectorAll(imgContainerSelector)).filter(isVisible)) {
            for (const img of Array.from(container.querySelectorAll('img')).filter(isVisible)) {
                if (seenImg.has(img)) continue;
                seenImg.add(img);
                const src = String(img.currentSrc || img.src || '');
                if (/avatar|profile/i.test(src)) continue;
                scopedImgs.push(src);
            }
        }
        return { document_counts, unmatched_doc_count, image_count: scopedImgs.length, image_srcs: scopedImgs };
    }"#
    .replace("__EXPECTED_NAMES__", &expected_names)
    .replace("__ATTACHMENT_CLASS_SELECTOR__", &attachment_class_selector)
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json()))
}

fn capture_attachment_baseline(
    config_path: &str,
    provider: Provider,
    expected_document_names: &[String],
) -> Result<AttachmentBaseline, String> {
    let script = build_attachment_baseline_script(provider, expected_document_names)?;
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": script }),
    )?;
    let value = parse_script_result(&res)?;
    serde_json::from_value(value).map_err(|_| "附件基線解析失敗".to_string())
}

#[cfg(test)]
fn build_attachment_probe_script(
    provider: Provider,
    expected_file_names: &[String],
) -> Result<String, String> {
    build_attachment_probe_script_with_baseline(
        provider,
        expected_file_names,
        &AttachmentBaseline::default(),
    )
}

fn build_attachment_probe_script_with_baseline(
    provider: Provider,
    expected_file_names: &[String],
    baseline: &AttachmentBaseline,
) -> Result<String, String> {
    let expected_names = serde_json::to_string(expected_file_names)
        .map_err(|_| "無法建立附件驗證 probe".to_string())?;
    let baseline_doc_counts = serde_json::to_string(&baseline.document_counts)
        .map_err(|_| "無法建立附件基線計數".to_string())?;
    let baseline_image_srcs = serde_json::to_string(&baseline.image_srcs)
        .map_err(|_| "無法建立附件圖片基線".to_string())?;
    if provider == Provider::Gemini {
        return Ok(r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const baselineDocCounts = __BASELINE_DOC_COUNTS__;
        const baselineUnmatchedDocCount = __BASELINE_UNMATCHED_DOC_COUNT__;
        const baselineImageSrcs = __BASELINE_IMAGE_SRCS__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const module = undefined;
__GEMINI_ATTACHMENT_PROJECTION_JS__
        const owned = resolveGeminiComposerRoot(document, composerSelectors, isVisible);
        if (!owned) {
            return {
                expected_count: expectedNames.length,
                observed_count: 0,
                missing_count: expectedNames.length,
                unexpected_count: 0,
                uploading: false,
                has_error: true,
                complete: false
            };
        }
        const proj = projectGeminiAttachments(
            owned.root,
            expectedNames,
            { document_counts: baselineDocCounts, unmatched_doc_count: baselineUnmatchedDocCount, image_srcs: baselineImageSrcs },
            isVisible,
        );
        const unmatchedDelta = Math.max(0, proj.unmatchedDocCount - baselineUnmatchedDocCount);
        const observedCount = proj.observedDocuments + unmatchedDelta;
        const unexpectedImages = proj.newImageCount || 0;
        const complete = proj.missingDocuments === 0
            && proj.unexpectedDocuments === 0
            && unexpectedImages === 0
            && observedCount === expectedNames.length
            && !proj.uploading
            && !proj.hasError;
        return {
            expected_count: expectedNames.length,
            observed_count: observedCount,
            missing_count: proj.missingDocuments,
            unexpected_count: proj.unexpectedDocuments + unexpectedImages,
            unexpected_image_count: unexpectedImages,
            new_image_count: unexpectedImages,
            uploading: proj.uploading,
            has_error: proj.hasError,
            complete
        };
    }"#
        .replace("__EXPECTED_NAMES__", &expected_names)
        .replace("__BASELINE_DOC_COUNTS__", &baseline_doc_counts)
        .replace(
            "__BASELINE_UNMATCHED_DOC_COUNT__",
            &baseline.unmatched_doc_count.to_string(),
        )
        .replace("__BASELINE_IMAGE_SRCS__", &baseline_image_srcs)
        .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
        .replace(
            "__GEMINI_ATTACHMENT_PROJECTION_JS__",
            include_str!("gemini_attachment_projection.js"),
        ));
    }
    let attachment_class_selector = serde_json::to_string(if provider == Provider::ChatGpt {
        "[class*=\"group/composer-attachment\"]"
    } else {
        "[class*=\"attachment\"]"
    })
    .map_err(|_| "無法建立附件 class probe".to_string())?;
    let is_gemini = if provider == Provider::Gemini {
        "true"
    } else {
        "false"
    };
    let script = r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const baselineDocCounts = __BASELINE_DOC_COUNTS__;
        const baselineUnmatchedDocCount = __BASELINE_UNMATCHED_DOC_COUNT__;
        const isGemini = __IS_GEMINI__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const composer = composerSelectors.map((selector) => document.querySelector(selector)).find(Boolean);
        const rawRoot = composer
            ? (composer.closest('[data-testid*="composer"]') ||
                composer.closest('input-area-v2') ||
                composer.closest('form') ||
                composer.parentElement)
            : null;
        const root = (rawRoot && rawRoot !== document.body && rawRoot !== document.documentElement) ? rawRoot : null;
        if (!composer || !root) {
            return {
                expected_count: expectedNames.length,
                observed_count: 0,
                missing_count: expectedNames.length,
                unexpected_count: 0,
                uploading: false,
                has_error: true,
                complete: false
            };
        }
        const candidateSelector = [
            '[data-testid*="attachment"]',
            '[data-testid*="file-chip"]',
            '[data-testid*="file-pill"]',
            '[data-testid*="file-preview"]',
            '[data-testid*="file-thumbnail"]',
            '[data-test-id*="file"]',
            'uploader-file-preview',
            'file-preview-chip',
            __ATTACHMENT_CLASS_SELECTOR__,
            '[class*="file-tile"]',
            '[class*="file-chip"]',
            '[class*="file-pill"]',
            '[class*="file-preview"]',
            '[class*="file-thumbnail"]',
            '[aria-label*="attachment" i]'
        ].join(',');
        const textFor = (el) => [
            el.innerText,
            el.textContent,
            el.getAttribute('aria-label'),
            el.getAttribute('title')
        ].filter(Boolean).join(' ').trim();
        const candidates = Array.from(root.querySelectorAll(candidateSelector)).filter(isVisible);
        const leaves = candidates.filter((candidate) =>
            !candidates.some((other) => other !== candidate && candidate.contains(other))
        );
        const filteredLeaves = leaves.filter((l) => {
            const ariaLabel = (l.getAttribute('aria-label') || '').toLowerCase();
            return !ariaLabel.startsWith('移除') && !ariaLabel.startsWith('remove');
        });
        const expectedCounts = new Map();
        for (const name of expectedNames) {
            expectedCounts.set(name, (expectedCounts.get(name) || 0) + 1);
        }
        const matchesExpected = (text, name) => {
            if (text.includes(name)) return true;
            const dot = name.lastIndexOf('.');
            if (dot < 0) return false;
            const escape = (part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
            return new RegExp(escape(name.slice(0, dot)) + '\\((?:[1-9][0-9]*|[0-9]{8}-[0-9]{6})\\)' + escape(name.slice(dot))).test(text);
        };
        const observedCounts = new Map();
        let unmatchedVisibleCandidates = 0;
        for (const candidate of filteredLeaves) {
            const text = textFor(candidate);
            const matches = Array.from(expectedCounts.keys())
                .filter((name) => matchesExpected(text, name))
                .sort((left, right) => right.length - left.length);
            if (matches.length > 0) {
                const name = matches[0];
                observedCounts.set(name, (observedCounts.get(name) || 0) + 1);
            } else {
                unmatchedVisibleCandidates += 1;
            }
        }
        if (!isGemini && observedCounts.size === 0) {
            const rootText = root.innerText || root.textContent || '';
            for (const [name] of expectedCounts) {
                let count = 0;
                let offset = 0;
                while (name && (offset = rootText.indexOf(name, offset)) !== -1) {
                    count += 1;
                    offset += name.length;
                }
                if (count > 0) observedCounts.set(name, count);
            }
            unmatchedVisibleCandidates = 0;
        }
        const unmatchedDelta = Math.max(0, unmatchedVisibleCandidates - baselineUnmatchedDocCount);
        let missingCount = 0;
        let unexpectedCount = unmatchedDelta;
        let observedCount = unmatchedDelta;
        for (const [name, expected] of expectedCounts) {
            const baseCount = Number(baselineDocCounts[name] || 0);
            const observed = Math.max(0, (observedCounts.get(name) || 0) - baseCount);
            observedCount += observed;
            missingCount += Math.max(0, expected - observed);
            unexpectedCount += Math.max(0, observed - expected);
        }
        const uploadingState = Array.from(root.querySelectorAll(
            '[aria-busy="true"], [role="progressbar"], mat-progress-spinner, mat-progress-bar, [data-state*="uploading" i], [data-status*="uploading" i], [data-testid*="progress" i]'
        )).some(isVisible);
        const uploadingText = filteredLeaves.some((candidate) =>
            /uploading|upload in progress|上傳中|正在上傳|上传中|正在上传/i.test(textFor(candidate))
        );
        const errorState = Array.from(root.querySelectorAll(
            '[data-state="error"], [data-status="error"], [data-testid*="upload-error" i], [aria-label*="upload failed" i]'
        )).some(isVisible);
        const errorText = filteredLeaves.some((candidate) =>
            /upload failed|failed to upload|上傳失敗|上传失败/i.test(textFor(candidate))
        );
        const uploading = uploadingState || uploadingText;
        const hasError = errorState || errorText;
        const complete = missingCount === 0 &&
            unexpectedCount === 0 &&
            observedCount === expectedNames.length &&
            !uploading &&
            !hasError;
        return {
            expected_count: expectedNames.length,
            observed_count: observedCount,
            missing_count: missingCount,
            unexpected_count: unexpectedCount,
            uploading,
            has_error: hasError,
            complete
        };
    }"#
    .replace("__EXPECTED_NAMES__", &expected_names)
    .replace("__BASELINE_DOC_COUNTS__", &baseline_doc_counts)
    .replace(
        "__BASELINE_UNMATCHED_DOC_COUNT__",
        &baseline.unmatched_doc_count.to_string(),
    )
    .replace("__IS_GEMINI__", is_gemini)
    .replace("__ATTACHMENT_CLASS_SELECTOR__", &attachment_class_selector)
    .replace(
        "__COMPOSER_SELECTORS__",
        provider.composer_selectors_json(),
    );
    Ok(script)
}

fn verify_attachment_completion(
    config_path: &str,
    provider: Provider,
    expected_file_names: &[String],
    baseline: &AttachmentBaseline,
    verbose: bool,
) -> Result<(), String> {
    if expected_file_names.is_empty() {
        return Ok(());
    }
    let script =
        build_attachment_probe_script_with_baseline(provider, expected_file_names, baseline)?;
    let verify_timeout = attachment_verify_timeout_for_count(expected_file_names.len());
    let deadline = McpOperationDeadline::from_timeout(verify_timeout)
        .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
    let mut tracker = AttachmentVerificationTracker::new(expected_file_names.len());
    let mut last_probe = None;
    loop {
        let response = call_mcp_tool_with_deadline(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": script }),
            Some(deadline),
        )
        .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        let value = parse_script_result(&response)
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        let probe: AttachmentProbe = serde_json::from_value(value)
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        if verbose && last_probe.as_ref() != Some(&probe) {
            println!("Attachment probe: {:?}", probe);
            last_probe = Some(probe.clone());
        }
        if tracker.observe(probe)? {
            if verbose {
                println!(
                    "{} verified {} attachment(s).",
                    provider.display_name(),
                    expected_file_names.len()
                );
            }
            return Ok(());
        }
        let remaining = deadline
            .phase_timeout(verify_timeout, "attachment verification poll")
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        if remaining <= ATTACHMENT_VERIFY_POLL_INTERVAL {
            return Err(ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string());
        }
        thread::sleep(ATTACHMENT_VERIFY_POLL_INTERVAL);
    }
}

/// Build a JS probe that counts document chips by filename and image previews
/// by non-zero natural dimensions.  Image previews in ChatGPT do not expose
/// their original filename, so we count visible ``<img>`` elements inside the
/// composer root whose naturalWidth/naturalHeight are positive.
#[allow(dead_code)]
fn build_typed_attachment_probe_script(
    provider: Provider,
    expected_document_names: &[String],
) -> Result<String, String> {
    build_typed_attachment_probe_script_with_baseline(
        provider,
        expected_document_names,
        &AttachmentBaseline::default(),
    )
}

fn build_typed_attachment_probe_script_with_baseline(
    provider: Provider,
    expected_document_names: &[String],
    baseline: &AttachmentBaseline,
) -> Result<String, String> {
    let expected_names = serde_json::to_string(expected_document_names)
        .map_err(|_| "無法建立 typed 附件驗證 probe".to_string())?;
    let baseline_doc_counts = serde_json::to_string(&baseline.document_counts)
        .map_err(|_| "無法建立 typed 附件基線計數".to_string())?;
    let baseline_image_srcs = serde_json::to_string(&baseline.image_srcs)
        .map_err(|_| "無法建立 typed 圖片基線清單".to_string())?;
    if provider == Provider::Gemini {
        return Ok(r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const baselineDocCounts = __BASELINE_DOC_COUNTS__;
        const baselineUnmatchedDocCount = __BASELINE_UNMATCHED_DOC_COUNT__;
        const baselineImageSrcs = __BASELINE_IMAGE_SRCS__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const module = undefined;
__GEMINI_ATTACHMENT_PROJECTION_JS__
        const owned = resolveGeminiComposerRoot(document, composerSelectors, isVisible);
        if (!owned) {
            return {
                document_count: 0,
                missing_documents: expectedNames.length,
                unexpected_documents: 0,
                image_count: 0,
                image_loaded: false,
                uploading: false,
                provider_error: true
            };
        }
        const proj = projectGeminiAttachments(
            owned.root,
            expectedNames,
            {
                document_counts: baselineDocCounts,
                unmatched_doc_count: baselineUnmatchedDocCount,
                image_srcs: baselineImageSrcs,
            },
            isVisible,
        );
        return {
            document_count: proj.observedDocuments,
            missing_documents: proj.missingDocuments,
            unexpected_documents: proj.unexpectedDocuments,
            image_count: proj.imageCount,
            image_loaded: proj.allImagesLoaded && proj.imageCount > 0,
            uploading: proj.uploading,
            provider_error: proj.hasError
        };
    }"#
        .replace("__EXPECTED_NAMES__", &expected_names)
        .replace("__BASELINE_DOC_COUNTS__", &baseline_doc_counts)
        .replace(
            "__BASELINE_UNMATCHED_DOC_COUNT__",
            &baseline.unmatched_doc_count.to_string(),
        )
        .replace("__BASELINE_IMAGE_SRCS__", &baseline_image_srcs)
        .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
        .replace(
            "__GEMINI_ATTACHMENT_PROJECTION_JS__",
            include_str!("gemini_attachment_projection.js"),
        ));
    }
    let attachment_class_selector = serde_json::to_string(if provider == Provider::ChatGpt {
        "[class*=\"group/composer-attachment\"]"
    } else {
        "[class*=\"attachment\"]"
    })
    .map_err(|_| "無法建立附件 class probe".to_string())?;
    let script = r#"() => {
        const expectedNames = __EXPECTED_NAMES__;
        const baselineDocCounts = __BASELINE_DOC_COUNTS__;
        const baselineUnmatchedDocCount = __BASELINE_UNMATCHED_DOC_COUNT__;
        const baselineImageSrcs = __BASELINE_IMAGE_SRCS__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none' &&
                style.visibility !== 'hidden' &&
                style.opacity !== '0' &&
                rect.width > 0 &&
                rect.height > 0;
        };
        const composer = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
        const rawRoot = composer
            ? (composer.closest('[data-testid*="composer"]') ||
                composer.closest('input-area-v2') ||
                composer.closest('form') ||
                composer.parentElement)
            : null;
        const root = (rawRoot && rawRoot !== document.body && rawRoot !== document.documentElement) ? rawRoot : null;
        if (!composer || !root) {
            return {
                document_count: 0,
                missing_documents: expectedNames.length,
                unexpected_documents: 0,
                image_count: 0,
                image_loaded: false,
                uploading: false,
                provider_error: true
            };
        }
        const docSelector = [
            '[class*="file-tile"]',
            '[data-testid*="file-chip"]',
            '[data-testid*="file-pill"]',
            '[data-testid*="file-preview"]',
            '[data-testid*="file-thumbnail"]',
            '[data-test-id*="file"]',
            'uploader-file-preview',
            'file-preview-chip',
            '[class*="file-chip"]',
            '[class*="file-pill"]',
            '[class*="file-preview"]',
            '[class*="file-thumbnail"]',
            __ATTACHMENT_CLASS_SELECTOR__
        ].join(',');
        const allTiles = Array.from(root.querySelectorAll(docSelector)).filter(isVisible);
        const docCandidates = allTiles.filter((t) =>
            !allTiles.some((o) => o !== t && t.contains(o))
        ).filter((l) => {
            const ariaLabel = (l.getAttribute('aria-label') || '').toLowerCase();
            return !ariaLabel.startsWith('移除') && !ariaLabel.startsWith('remove');
        });
        const textFor = (el) => [
            el.innerText, el.textContent,
            el.getAttribute('aria-label'), el.getAttribute('title')
        ].filter(Boolean).join(' ').trim();
        const expectedCounts = new Map();
        for (const name of expectedNames) {
            expectedCounts.set(name, (expectedCounts.get(name) || 0) + 1);
        }
        const matchesExpected = (text, name) => {
            if (text.includes(name)) return true;
            const dot = name.lastIndexOf('.');
            if (dot < 0) return false;
            const escape = (part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
            return new RegExp(escape(name.slice(0, dot)) + '\\((?:[1-9][0-9]*|[0-9]{8}-[0-9]{6})\\)' + escape(name.slice(dot))).test(text);
        };
        const isImageOnlyTile = (candidate) => {
            const text = textFor(candidate);
            const hasNonAvatarImage = Array.from(candidate.querySelectorAll('img') || []).some((img) => {
                const src = String(img.currentSrc || img.src || '');
                return !/avatar|profile/i.test(src);
            });
            if (!hasNonAvatarImage) return false;
            if (expectedNames.some((name) => matchesExpected(text, name))) return false;
            const extensions = Array.from(text.matchAll(/\.([a-z0-9]{1,8})\b/gi), (match) => match[0]);
            return extensions.length === 0 || extensions.every((extension) =>
                /^\.(?:png|jpe?g|webp|gif|bmp|avif|heic|heif|tiff?)$/i.test(extension)
            );
        };
        const observedCounts = new Map();
        let unmatchedDocs = 0;
        for (const candidate of docCandidates) {
            if (isImageOnlyTile(candidate)) continue;
            const text = textFor(candidate);
            const matches = Array.from(expectedCounts.keys())
                .filter((name) => matchesExpected(text, name))
                .sort((a, b) => b.length - a.length);
            if (matches.length > 0) {
                const name = matches[0];
                observedCounts.set(name, (observedCounts.get(name) || 0) + 1);
            } else {
                unmatchedDocs += 1;
            }
        }
        let documentCount = 0;
        let missingDocuments = 0;
        let unexpectedDocuments = Math.max(0, unmatchedDocs - baselineUnmatchedDocCount);
        for (const [name, expected] of expectedCounts) {
            const baseCount = Number(baselineDocCounts[name] || 0);
            const observed = Math.max(0, (observedCounts.get(name) || 0) - baseCount);
            documentCount += observed;
            missingDocuments += Math.max(0, expected - observed);
            unexpectedDocuments += Math.max(0, observed - expected);
        }
        const imgContainerSelector = [
            '[data-testid*="attachment"]',
            '[data-testid*="file-"]',
            '[data-testid*="image"]',
            '[data-test-id*="file"]',
            '[class*="attachment"]',
            '[class*="file-"]',
            '[class*="preview"]',
            '[class*="thumbnail"]',
            'uploader-file-preview',
            'uploader-image-preview',
            'file-preview-chip',
            __ATTACHMENT_CLASS_SELECTOR__
        ].join(',');
        const scopedImgs = [];
        const seenImg = new Set();
        for (const container of Array.from(root.querySelectorAll(imgContainerSelector)).filter(isVisible)) {
            for (const img of Array.from(container.querySelectorAll('img')).filter(isVisible)) {
                if (seenImg.has(img)) continue;
                seenImg.add(img);
                const src = String(img.currentSrc || img.src || '');
                if (/avatar|profile/i.test(src)) continue;
                scopedImgs.push(img);
            }
        }
        const baseImageMultiset = new Map();
        for (const src of baselineImageSrcs) {
            baseImageMultiset.set(src, (baseImageMultiset.get(src) || 0) + 1);
        }
        const newImgCandidates = [];
        for (const img of scopedImgs) {
            const src = String(img.currentSrc || img.src || '');
            const rem = baseImageMultiset.get(src) || 0;
            if (rem > 0) {
                baseImageMultiset.set(src, rem - 1);
            } else {
                newImgCandidates.push(img);
            }
        }
        let imageCount = 0;
        let allNewLoaded = newImgCandidates.length > 0;
        for (const img of newImgCandidates) {
            if (img.complete && img.naturalWidth > 0 && img.naturalHeight > 0) {
                imageCount += 1;
            } else {
                allNewLoaded = false;
            }
        }
        const uploadingState = Array.from(root.querySelectorAll(
            '[aria-busy="true"], [role="progressbar"], mat-progress-spinner, mat-progress-bar, [data-state*="uploading" i], [data-status*="uploading" i]'
        )).some(isVisible);
        const uploadingText = docCandidates.some((c) =>
            /uploading|upload in progress|上傳中|正在上傳/i.test(textFor(c))
        );
        const errorState = Array.from(root.querySelectorAll(
            '[data-state="error"], [data-status="error"], [data-testid*="upload-error" i]'
        )).some(isVisible);
        const errorText = docCandidates.some((c) =>
            /upload failed|failed to upload|上傳失敗/i.test(textFor(c))
        );
        return {
            document_count: documentCount,
            missing_documents: missingDocuments,
            unexpected_documents: unexpectedDocuments,
            image_count: imageCount,
            image_loaded: allNewLoaded && imageCount > 0,
            uploading: uploadingState || uploadingText,
            provider_error: errorState || errorText
        };
    }"#
    .replace("__EXPECTED_NAMES__", &expected_names)
    .replace("__BASELINE_DOC_COUNTS__", &baseline_doc_counts)
    .replace(
        "__BASELINE_UNMATCHED_DOC_COUNT__",
        &baseline.unmatched_doc_count.to_string(),
    )
    .replace("__BASELINE_IMAGE_SRCS__", &baseline_image_srcs)
    .replace("__ATTACHMENT_CLASS_SELECTOR__", &attachment_class_selector)
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json());
    Ok(script)
}

/// Verify a mixed (document + image) attachment upload using typed evidence:
/// document chips matched by filename, image previews matched by count
/// delta and non-zero natural dimensions.  Returns a sanitized summary.
fn verify_typed_attachment_completion(
    config_path: &str,
    provider: Provider,
    expectations: &AttachmentExpectations,
    baseline: &AttachmentBaseline,
    verbose: bool,
) -> Result<AttachmentProbeSummary, String> {
    if expectations.document_names.is_empty() && expectations.image_count == 0 {
        return Ok(AttachmentProbeSummary {
            mode: "typed_mixed_v1",
            failure_stage: None,
            failure_reason: None,
            expected_documents: 0,
            observed_documents: 0,
            expected_images: 0,
            observed_images: 0,
            missing_documents: 0,
            unexpected_documents: 0,
            uploading: false,
            provider_error: false,
        });
    }
    let script = build_typed_attachment_probe_script_with_baseline(
        provider,
        &expectations.document_names,
        baseline,
    )?;
    let total_count = expectations.document_names.len() + expectations.image_count;
    let verify_timeout = attachment_verify_timeout_for_count(total_count);
    let deadline = McpOperationDeadline::from_timeout(verify_timeout)
        .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
    let mut tracker = TypedAttachmentTracker::new(expectations);
    loop {
        let response = call_mcp_tool_with_deadline(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": script }),
            Some(deadline),
        )
        .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        let value = parse_script_result(&response)
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        let probe: TypedAttachmentProbe = serde_json::from_value(value)
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        match tracker.observe(&probe, expectations) {
            Ok(true) => {
                if verbose {
                    println!(
                        "{} verified {} document(s) and {} image(s).",
                        provider.display_name(),
                        expectations.document_names.len(),
                        expectations.image_count
                    );
                }
                return Ok(AttachmentProbeSummary::new(expectations, &probe));
            }
            Ok(false) => {}
            Err(reason) => {
                let _summary = AttachmentProbeSummary::new(expectations, &probe)
                    .with_failure("verification", &reason);
                return Err(format!(
                    "{}:{}",
                    ATTACHMENT_VERIFICATION_FAILURE_CODE, reason
                ));
            }
        }
        let remaining = deadline
            .phase_timeout(verify_timeout, "typed attachment verification poll")
            .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
        if remaining <= ATTACHMENT_VERIFY_POLL_INTERVAL {
            if verbose {
                println!(
                    "Typed attachment verification timeout diagnostic: docs={} missing={} unexpected={} images={} loaded={} uploading={} error={}",
                    probe.document_count,
                    probe.missing_documents,
                    probe.unexpected_documents,
                    probe.image_count,
                    u8::from(probe.image_loaded),
                    u8::from(probe.uploading),
                    u8::from(probe.provider_error)
                );
            }
            return Err(format!(
                "{}:verification_timeout",
                ATTACHMENT_VERIFICATION_FAILURE_CODE
            ));
        }
        thread::sleep(ATTACHMENT_VERIFY_POLL_INTERVAL);
    }
}

fn upload_attachments_via_file_chooser(
    config_path: &str,
    provider: Provider,
    image_paths: &[String],
    file_paths: &[String],
    verbose: bool,
) -> Result<(), String> {
    let total = image_paths.len() + file_paths.len();
    for (index, path) in image_paths.iter().chain(file_paths.iter()).enumerate() {
        let canonical_path = std::fs::canonicalize(path)
            .map_err(|_| "Failed to resolve an attachment for native upload".to_string())?;
        let file_path = canonical_path.to_string_lossy().to_string();

        if provider == Provider::Gemini {
            let is_image = index < image_paths.len();
            let token = uuid::Uuid::new_v4().to_string();
            let token_json =
                serde_json::to_string(&token).map_err(|_| "Upload token failed".to_string())?;
            let marker = format!(
                "() => {{ window.__ask_bridge_upload_token = {}; return true; }}",
                token_json
            );
            call_mcp_tool(
                config_path,
                "evaluate_script",
                serde_json::json!({ "function": marker }),
            )?;
            let output = Command::new("node")
                .arg("-e")
                .arg(include_str!("gemini_upload.js"))
                .arg(&token)
                .arg(&file_path)
                .arg(if is_image { "image" } else { "document" })
                .output()
                .map_err(|_| "Gemini native upload helper unavailable".to_string())?;
            if !output.status.success() {
                if verbose {
                    eprintln!(
                        "Gemini upload diagnostic: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                return Err("Gemini native file upload failed".to_string());
            }
            continue;
        }

        if provider == Provider::ChatGpt {
            let is_image = index < image_paths.len();
            let token = uuid::Uuid::new_v4().to_string();
            let token_json =
                serde_json::to_string(&token).map_err(|_| "Upload token failed".to_string())?;
            let marker = format!(
                "() => {{ window.__ask_bridge_upload_token = {}; return true; }}",
                token_json
            );
            call_mcp_tool(
                config_path,
                "evaluate_script",
                serde_json::json!({ "function": marker }),
            )?;
            let output = Command::new("node")
                .arg("-e")
                .arg(include_str!("chatgpt_upload.js"))
                .arg(&token)
                .arg(&file_path)
                .arg(if is_image { "image" } else { "document" })
                .output()
                .map_err(|_| "ChatGPT native upload helper unavailable".to_string())?;
            if !output.status.success() {
                if verbose {
                    eprintln!(
                        "ChatGPT upload diagnostic: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                return Err("ChatGPT native file upload failed".to_string());
            }
            continue;
        }

        let snapshot = take_snapshot_text(config_path)
            .map_err(|_| "Native attachment upload menu was unavailable".to_string())?;
        let menu_uid = match provider {
            Provider::Gemini => {
                find_snapshot_uid(&snapshot, &["上傳與工具"], &["更多", "雲端", "drive"])
                    .or_else(|| find_snapshot_uid(&snapshot, &["upload"], &["drive"]))
            }
            Provider::ChatGpt => find_snapshot_uid(&snapshot, &["新增檔案和更多內容"], &[])
                .or_else(|| find_snapshot_uid(&snapshot, &["attach"], &["settings", "menu"])),
            Provider::Claude => find_snapshot_uid(&snapshot, &["attach"], &["settings", "menu"])
                .or_else(|| find_snapshot_uid(&snapshot, &["upload"], &["drive"])),
        }
        .ok_or_else(|| {
            format!(
                "Could not find {} upload menu in page snapshot",
                provider.display_name()
            )
        })?;

        call_mcp_tool(
            config_path,
            "click",
            serde_json::json!({
                "uid": menu_uid,
                "includeSnapshot": false
            }),
        )
        .map_err(|_| "Native attachment upload menu did not open".to_string())?;
        thread::sleep(Duration::from_millis(500));

        let snapshot = take_snapshot_text(config_path)
            .map_err(|_| "Native attachment upload chooser was unavailable".to_string())?;
        let upload_uid = match provider {
            Provider::Gemini => find_snapshot_uid(&snapshot, &["上傳檔案"], &["雲端", "drive"])
                .or_else(|| find_snapshot_uid(&snapshot, &["upload", "file"], &["drive"])),
            Provider::ChatGpt => find_snapshot_uid(&snapshot, &["新增相片與檔案"], &[])
                .or_else(|| find_snapshot_uid(&snapshot, &["上傳檔案"], &["雲端"]))
                .or_else(|| find_snapshot_uid(&snapshot, &["file"], &["drive", "connect"])),
            Provider::Claude => {
                find_snapshot_uid(&snapshot, &["upload", "file"], &["drive", "connect"])
                    .or_else(|| find_snapshot_uid(&snapshot, &["file"], &["drive", "connect"]))
            }
        }
        .unwrap_or_else(|| menu_uid.clone());

        if verbose {
            println!(
                "Uploading attachment {}/{} to {} with the native file chooser...",
                index + 1,
                total,
                provider.display_name(),
            );
        }
        call_mcp_tool(
            config_path,
            "upload_file",
            serde_json::json!({
                "uid": upload_uid,
                "filePath": file_path,
                "includeSnapshot": false
            }),
        )
        .map_err(|_| "Native attachment upload did not start".to_string())?;
    }

    Ok(())
}

fn run_native_then_fallback<Native, Fallback>(
    native: Native,
    fallback: Fallback,
) -> Result<(), String>
where
    Native: FnOnce() -> Result<(), String>,
    Fallback: FnOnce() -> Result<(), String>,
{
    match native() {
        Ok(()) => Ok(()),
        Err(_) => {
            fallback()?;
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocumentUploadPolicy {
    NativeOnly,
    NativeThenDataTransferFallback,
}

fn document_upload_policy(provider: Provider) -> DocumentUploadPolicy {
    match provider {
        Provider::ChatGpt => DocumentUploadPolicy::NativeOnly,
        Provider::Claude => DocumentUploadPolicy::NativeThenDataTransferFallback,
        Provider::Gemini => DocumentUploadPolicy::NativeOnly,
    }
}

/// Map a file extension to a MIME type. Covers common image and document formats.
/// `ext` is expected to already be lowercased by the caller.
fn mime_type_for_extension(ext: &str) -> &'static str {
    match ext {
        // Images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        // Documents
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "rtf" => "application/rtf",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "json" => "application/json",
        "yaml" | "yml" => "text/yaml",
        "ts" => "text/typescript",
        "tsx" => "text/typescript",
        "js" | "mjs" | "cjs" => "text/javascript",
        "jsx" => "text/javascript",
        "css" => "text/css",
        "py" => "text/x-python",
        "rb" => "text/x-ruby",
        "go" => "text/x-go",
        "rs" => "text/x-rust",
        "java" => "text/x-java",
        "kt" => "text/x-kotlin",
        "c" => "text/x-c",
        "h" => "text/x-c",
        "cpp" | "cc" | "cxx" => "text/x-c++",
        "hpp" => "text/x-c++",
        "cs" => "text/x-csharp",
        "swift" => "text/x-swift",
        "php" => "text/x-php",
        "sh" => "application/x-sh",
        "bash" => "application/x-sh",
        "zsh" => "application/x-sh",
        "sql" => "application/sql",
        "toml" => "application/toml",
        "ini" => "text/plain",
        "log" => "text/plain",
        // Archives
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "bz2" => "application/x-bzip2",
        "7z" => "application/x-7z-compressed",
        // Audio
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        // Video
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

/// Upload local image and/or document files to the provider prompt composer using the
/// best available provider-specific upload mechanism.
/// Returns an error string if any attachment fails to upload.
fn upload_attachments_via_data_transfer(
    config_path: &str,
    provider: Provider,
    image_paths: &[String],
    file_paths: &[String],
    verbose: bool,
) -> Result<(), String> {
    let total = image_paths.len() + file_paths.len();
    if total == 0 {
        return Ok(());
    }

    if verbose {
        println!(
            "Attaching {} attachment(s) ({} image(s), {} file(s)) to the prompt...",
            total,
            image_paths.len(),
            file_paths.len()
        );
    }

    // Build a JSON array of { name, mime, base64 } objects. Images first, then other files.
    // We pass raw base64 + mime and decode in JS to avoid `fetch(data:...)` which ChatGPT's
    // Content-Security-Policy blocks (results in "Failed to fetch").
    let mut files_json = Vec::new();
    for path in image_paths.iter().chain(file_paths.iter()) {
        let bytes = std::fs::read(path).map_err(|_| "Failed to read an attachment".to_string())?;
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let mime = mime_type_for_extension(&ext);
        let b64 = general_purpose::STANDARD.encode(&bytes);
        let file_name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_string();
        files_json.push(serde_json::json!({
            "name": file_name,
            "mime": mime,
            "base64": b64
        }));
    }

    let files_json_str = serde_json::to_string(&files_json)
        .map_err(|_| "Failed to serialize attachment data".to_string())?;
    let composer_selectors = provider.composer_selectors_json();
    // Build JS without raw strings to avoid r#"..."# termination conflicts
    let js = "() => {\n".to_string()
        + "    window.__upload_images_status = 'pending';\n"
        + "    (async () => {\n"
        + "        try {\n"
        + &format!("            const filesData = {};\n", files_json_str)
        + "            const decodeB64 = (b64) => {\n"
        + "                const bin = atob(b64);\n"
        + "                const len = bin.length;\n"
        + "                const bytes = new Uint8Array(len);\n"
        + "                for (let i = 0; i < len; i++) bytes[i] = bin.charCodeAt(i);\n"
        + "                return bytes;\n"
        + "            };\n"
        + "            const fileObjects = filesData.map((f) => {\n"
        + "                const bytes = decodeB64(f.base64);\n"
        + "                const blob = new Blob([bytes], { type: f.mime || 'application/octet-stream' });\n"
        + "                return new File([blob], f.name, { type: blob.type });\n"
        + "            });\n"
        + &format!(
            "            const composerSelectors = {};\n",
            composer_selectors
        )
        + "            const el = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);\n"
        + "            if (!el) {\n"
        + "                window.__upload_images_status = 'error: composer not found';\n"
        + "                return;\n"
        + "            }\n"
        + "            el.focus();\n"
        + "            const fileInputs = Array.from(document.querySelectorAll('input[type=\"file\"]'));\n"
        + "            // Pick the file input whose `accept` attribute covers every attached file.\n"
        + "            // An input accepts a file when accept is empty, contains `*/*` or a matching\n"
        + "            // wildcard (e.g. `image/*`), or lists the file's exact MIME type.\n"
        + "            const accepts = (input, file) => {\n"
        + "                const acc = (input.getAttribute('accept') || '').trim();\n"
        + "                if (!acc) return true;\n"
        + "                const parts = acc.split(',').map(s => s.trim().toLowerCase()).filter(Boolean);\n"
        + "                const mime = (file.type || '').toLowerCase();\n"
        + "                const top = mime.split('/')[0];\n"
        + "                return parts.some(p => p === '*/*' || p === mime || (p.endsWith('/*') && top && p === top + '/*'));\n"
        + "            };\n"
        + "            const fileInput = fileInputs.find(i => fileObjects.every(f => accepts(i, f)))\n"
        + "                || fileInputs.find(i => !i.getAttribute('accept'))\n"
        + "                || fileInputs[0];\n"
        + "            if (fileInput) {\n"
        + "                const dt = new DataTransfer();\n"
        + "                for (const f of fileObjects) dt.items.add(f);\n"
        + "                fileInput.files = dt.files;\n"
        + "                fileInput.dispatchEvent(new Event('change', { bubbles: true }));\n"
        + "                window.__upload_images_status = 'success:file-input';\n"
        + "                return;\n"
        + "            }\n"
        + "            const dt = new DataTransfer();\n"
        + "            for (const f of fileObjects) dt.items.add(f);\n"
        + "            const targets = [el, el.closest('form'), document.querySelector('main'), document.body].filter(Boolean);\n"
        + "            for (const target of targets) {\n"
        + "                for (const type of ['dragenter', 'dragover', 'drop']) {\n"
        + "                    target.dispatchEvent(new DragEvent(type, {\n"
        + "                        bubbles: true, cancelable: true, dataTransfer: dt\n"
        + "                    }));\n"
        + "                }\n"
        + "            }\n"
        + "            const pasteEvent = new ClipboardEvent('paste', {\n"
        + "                bubbles: true, cancelable: true, clipboardData: dt\n"
        + "            });\n"
        + "            el.dispatchEvent(pasteEvent);\n"
        + "            window.__upload_images_status = 'success:drop';\n"
        + "        } catch (e) {\n"
        + "            window.__upload_images_status = 'error: ' + e.message;\n"
        + "        }\n"
        + "    })();\n"
        + "    return true;\n"
        + "}";

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )
    .map_err(|_| "Failed to initiate attachment upload script".to_string())?;

    let start_parsed = parse_script_result(&start_res)
        .map_err(|_| "Failed to initiate attachment upload script".to_string())?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate attachment upload script".to_string());
    }

    // Poll for completion. Allow up to ~60s for large document uploads.
    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 300 {
        thread::sleep(Duration::from_millis(200));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": "() => window.__upload_images_status || 'pending'" }),
        )
        .map_err(|_| "Attachment upload status was unavailable".to_string())?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|r| r.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err("Attachment upload failed".to_string());
    }
    if status == "pending" {
        return Err("Timed out waiting for attachments to upload".to_string());
    }

    if verbose {
        println!("Attachments attached successfully ({})", status);
    }

    Ok(())
}

/// Upload every attachment and then require an exact, healthy filename
/// multiset to remain unchanged across two probes before the prompt may be
/// typed or submitted.
fn upload_attachments_to_provider(
    config_path: &str,
    provider: Provider,
    image_paths: &[String],
    file_paths: &[String],
    summary: &AttachmentSummary,
    verbose: bool,
) -> Result<(Option<AttachmentProbeSummary>, AttachmentBaseline), String> {
    if summary.count() != image_paths.len() + file_paths.len() {
        return Err("附件摘要數量不一致".to_string());
    }

    // Typed mixed-attachment upload sequence (verified_mixed_attachment_upload_v1):
    // 1. Upload documents first (native chooser / fallback).
    // 2. If images are present, upload them via DataTransfer after documents
    //    are stable.
    // 3. Verify the full mixed set with the typed verifier (document filename
    //    multiset + image preview delta + natural dimensions).  If only
    //    documents are present, the legacy filename-multiset verifier is
    //    reused for backward compatibility.
    let has_images = !image_paths.is_empty();
    let expectations = AttachmentExpectations::new(file_paths, image_paths)
        .map_err(|_| ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string())?;
    let baseline = if image_paths.is_empty() && file_paths.is_empty() {
        AttachmentBaseline::default()
    } else {
        capture_attachment_baseline(config_path, provider, &expectations.document_names)?
    };

    // 1. Documents first.
    match document_upload_policy(provider) {
        DocumentUploadPolicy::NativeOnly => {
            for path in file_paths {
                upload_attachments_via_file_chooser(
                    config_path,
                    provider,
                    &[],
                    std::slice::from_ref(path),
                    verbose,
                )?;
            }
        }
        DocumentUploadPolicy::NativeThenDataTransferFallback => {
            for path in file_paths {
                run_native_then_fallback(
                    || {
                        upload_attachments_via_file_chooser(
                            config_path,
                            provider,
                            &[],
                            std::slice::from_ref(path),
                            verbose,
                        )
                    },
                    || {
                        upload_attachments_via_data_transfer(
                            config_path,
                            provider,
                            &[],
                            std::slice::from_ref(path),
                            verbose,
                        )
                    },
                )?;
            }
        }
    }

    // 2. Images after documents (Gemini & ChatGPT strictly native CDP, Claude DataTransfer).
    if has_images {
        match provider {
            Provider::Gemini | Provider::ChatGpt => {
                upload_attachments_via_file_chooser(
                    config_path,
                    provider,
                    image_paths,
                    &[],
                    verbose,
                )?;
            }
            Provider::Claude => {
                upload_attachments_via_data_transfer(
                    config_path,
                    provider,
                    image_paths,
                    &[],
                    verbose,
                )?;
            }
        }
        // 3. Typed verification for the mixed set.
        let typed_summary = verify_typed_attachment_completion(
            config_path,
            provider,
            &expectations,
            &baseline,
            verbose,
        )?;
        Ok((Some(typed_summary), baseline))
    } else {
        // Documents-only: use the filename-multiset verifier against pre-upload baseline.
        verify_attachment_completion(
            config_path,
            provider,
            &summary.file_names,
            &baseline,
            verbose,
        )?;
        Ok((None, baseline))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatGptStateOwnerRelation {
    Marker,
    Descendant,
}

impl ChatGptStateOwnerRelation {
    fn from_projection(value: &str) -> Result<Self, String> {
        match value {
            "marker" => Ok(Self::Marker),
            "descendant" => Ok(Self::Descendant),
            _ => Err("reasoning slider state owner relation is invalid".to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatGptFocusOwnerRelation {
    StateOwner,
    Descendant,
}

impl ChatGptFocusOwnerRelation {
    fn from_projection(value: &str) -> Result<Self, String> {
        match value {
            "state_owner" => Ok(Self::StateOwner),
            "descendant" => Ok(Self::Descendant),
            _ => Err("reasoning slider focus owner relation is invalid".to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatGptRoleEvidence {
    Slider,
    NativeRange,
    Missing,
    Conflict,
}

impl ChatGptRoleEvidence {
    fn from_projection(value: &str) -> Result<Self, String> {
        match value {
            "slider" => Ok(Self::Slider),
            "native_range" => Ok(Self::NativeRange),
            "missing" => Ok(Self::Missing),
            "conflict" => Ok(Self::Conflict),
            _ => Err("reasoning slider role evidence is invalid".to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChatGptSliderState {
    min: i64,
    max: i64,
    now: i64,
    matched: bool,
    announcement_present: bool,
    focused: bool,
    marker_present: bool,
    marker_count: usize,
    role_slider: bool,
    state_owner_relation: Option<ChatGptStateOwnerRelation>,
    focus_owner_relation: Option<ChatGptFocusOwnerRelation>,
    role_evidence: ChatGptRoleEvidence,
    ordinal_present: bool,
    ordinal_current: Option<i64>,
    ordinal_total: Option<i64>,
    ordinal_consistent: bool,
    ordinal_conflict: bool,
    semantic_effort: Option<ReasoningEffort>,
    semantic_conflict: bool,
    /// v6: number of lock ticks reported by the resolver (`None` when the
    /// resolver could not enumerate a lock map at all).
    tick_count: Option<i64>,
    /// v6: whether the resolver enumerated a usable lock map (root + ticks).
    lock_map_present: bool,
    /// v6: absolute slider values whose tick carries `data-locked="true"`.
    locked_positions: Vec<i64>,
    /// v6: current position is locked (root mark, lock map membership or an
    /// upgrade hint in the announcement).
    current_locked: bool,
    /// v6: an announcement exists but carries no recognizable effort label.
    semantic_unknown: bool,
}

/// Labeled ordered domains are bounded; anything outside this span is treated
/// as third-party UI contract drift and fails closed.
const MIN_LABELED_DOMAIN_SPAN: i64 = 2;
const MAX_LABELED_DOMAIN_SPAN: i64 = 8;

impl ChatGptSliderState {
    fn has_ordinal_evidence(&self) -> bool {
        self.ordinal_present || self.ordinal_current.is_some() || self.ordinal_total.is_some()
    }

    fn requires_bounded_ordinal(&self) -> bool {
        self.marker_present || self.has_ordinal_evidence()
    }

    fn span(&self) -> i64 {
        self.max - self.min + 1
    }

    /// v6 label-driven domain validation. The domain size is a consistency
    /// check, never a hard-coded three-state profile: what must hold is that
    /// the announced ordinal matches the announced span, that any lock map is
    /// complete, and that lock evidence agrees with the current value.
    fn validate_ordered_domain(&self) -> Result<(), String> {
        if !self.marker_present || self.marker_count != 1 {
            return Err("Model switch failed: reasoning slider marker is missing".to_string());
        }
        if self.state_owner_relation.is_none() || self.focus_owner_relation.is_none() {
            return Err(
                "Model switch failed: reasoning slider control bundle is invalid".to_string(),
            );
        }
        if self.role_evidence == ChatGptRoleEvidence::Conflict {
            return Err(
                "Model switch failed: reasoning slider role conflicts with its control".to_string(),
            );
        }
        let span = self.span();
        if !(MIN_LABELED_DOMAIN_SPAN..=MAX_LABELED_DOMAIN_SPAN).contains(&span)
            || self.now < self.min
            || self.now > self.max
        {
            return Err(
                "Model switch failed: reasoning slider state profile is invalid".to_string(),
            );
        }
        if self.ordinal_present
            && (self.ordinal_conflict
                || !self.ordinal_consistent
                || self.ordinal_total != Some(span)
                || self.ordinal_current != Some(self.now - self.min + 1))
        {
            return Err("Model switch failed: reasoning slider ordinal conflict".to_string());
        }
        if self.semantic_conflict {
            return Err("Model switch failed: reasoning slider semantic conflict".to_string());
        }
        if self.lock_map_present {
            let tick_count = self.tick_count.unwrap_or(-1);
            if tick_count != span {
                return Err(format!(
                    "Model switch failed: reasoning slider lock map has {} ticks for {} positions",
                    tick_count, span
                ));
            }
            if self
                .locked_positions
                .iter()
                .any(|position| *position < self.min || *position > self.max)
            {
                return Err(
                    "Model switch failed: reasoning slider lock map is out of range".to_string(),
                );
            }
            if self.current_locked != self.locked_positions.contains(&self.now) {
                return Err(
                    "Model switch failed: reasoning slider lock evidence conflicts".to_string(),
                );
            }
        }
        Ok(())
    }

    fn same_observable_state(&self, other: &Self) -> bool {
        self.min == other.min
            && self.max == other.max
            && self.now == other.now
            && self.matched == other.matched
            && self.announcement_present == other.announcement_present
            && self.focused == other.focused
            && self.marker_present == other.marker_present
            && self.marker_count == other.marker_count
            && self.role_slider == other.role_slider
            && self.state_owner_relation == other.state_owner_relation
            && self.focus_owner_relation == other.focus_owner_relation
            && self.role_evidence == other.role_evidence
            && self.ordinal_present == other.ordinal_present
            && self.ordinal_current == other.ordinal_current
            && self.ordinal_total == other.ordinal_total
            && self.ordinal_consistent == other.ordinal_consistent
            && self.ordinal_conflict == other.ordinal_conflict
            && self.semantic_effort == other.semantic_effort
            && self.semantic_conflict == other.semantic_conflict
            && self.tick_count == other.tick_count
            && self.lock_map_present == other.lock_map_present
            && self.locked_positions == other.locked_positions
            && self.current_locked == other.current_locked
            && self.semantic_unknown == other.semantic_unknown
    }

    /// Cross-read stability predicate for the accepted selection.
    ///
    /// Plan line 64: the domain window (`min`/`max`) is deliberately excluded
    /// because the live page can re-render its span between two reads (F2)
    /// while the selected value, its direct label and the lock state stay
    /// identical. Every individual read is still validated by
    /// `validate_ordered_domain`, so `now` always falls inside that read's own
    /// `[min, max]`.
    fn same_target_observation(&self, other: &Self) -> bool {
        self.now == other.now
            && self.semantic_effort == other.semantic_effort
            && self.matched
            && other.matched
            && !self.semantic_unknown
            && !other.semantic_unknown
            && !self.current_locked
            && !other.current_locked
    }
}

/// Records the directly observed page label per `(min, max)` window and
/// per-position value.
///
/// The verified receipt reports how many distinct positions carried a
/// recognizable label *inside the exact window that carried the accepted
/// selection* (plan B-01). Reads taken while the page was re-rendering under a
/// different window are still validated for movement, but they never inflate
/// the count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ChatGptLabeledPositionLedger {
    windows: BTreeMap<(i64, i64), BTreeMap<i64, ReasoningEffort>>,
}

impl ChatGptLabeledPositionLedger {
    fn observe(&mut self, state: &ChatGptSliderState) -> Result<(), String> {
        state.validate_ordered_domain()?;
        let Some(effort) = state.semantic_effort else {
            return Ok(());
        };
        let window = self.windows.entry((state.min, state.max)).or_default();
        if let Some(existing) = window.get(&state.now)
            && *existing != effort
        {
            return Err(
                "Model switch failed: reasoning slider semantic calibration conflict".to_string(),
            );
        }
        if window
            .iter()
            .any(|(position, value)| *position != state.now && *value == effort)
        {
            return Err(
                "Model switch failed: reasoning slider duplicate semantic labels".to_string(),
            );
        }
        window.insert(state.now, effort);
        Ok(())
    }

    /// Distinct labeled positions observed inside the given window.
    fn window_count(&self, min: i64, max: i64) -> u8 {
        self.windows
            .get(&(min, max))
            .map(|window| u8::try_from(window.len()).unwrap_or(u8::MAX))
            .unwrap_or(0)
    }
}

fn chatgpt_reasoning_control_bundle_resolver_js() -> &'static str {
    include_str!("chatgpt_control_bundle_resolver.js")
}

fn build_chatgpt_model_selection_script(target_json: &str) -> String {
    let template = r##"() => {
    window.__switch_model_status = 'pending';
    (async () => {
        try {
            const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
            const norm = (value) => (value || '').toLowerCase().replace(/[^\p{Letter}\p{Number}]+/gu, '');
            const aliases = {
                '中等': '中',
                '中等推理': '中',
                '高推理': '高',
                '即時推理': '即時',
                'instant': '即時',
                'fast': '即時',
                'light': '即時',
                'low': '即時',
                'medium': '中',
                'standard': '中',
                'thinking': '中',
                'high': '高',
                'heavy': '高',
                'extended': '高'
            };
            const canonical = (value) => {
                const normalized = norm(value)
                    .replace(/^(已選取|已選|selected|currentlyselected)/, '')
                    .replace(/(已選取|已選|selected|currentlyselected)$/, '');
                return aliases[normalized] || normalized;
            };
            const target = canonical(__TARGET_MODEL__);
            if (!target) {
                window.__switch_model_status = 'error: empty target';
                return;
            }
            const isVisible = (element) => {
                if (!element) return false;
                const style = window.getComputedStyle(element);
                const rect = element.getBoundingClientRect();
                return style.display !== 'none' && style.visibility !== 'hidden' &&
                    style.opacity !== '0' && rect.width > 0 && rect.height > 0;
            };
            const isVisibleOrOwned = (element) => isVisible(element) ||
                isVisible(element.closest('[role="menuitemradio"], [role="radio"], label'));
            const labelValues = (element) => [
                element?.getAttribute('aria-label'),
                element?.getAttribute('title'),
                element?.innerText,
                element?.textContent
            ].filter(Boolean).map((value) => value.trim()).filter(Boolean);
            const labelOf = (element) => labelValues(element).join(' ');
            const matchesTarget = (element) => labelValues(element).some((value) =>
                canonical(value) === target
            );
            const hasCheckedEvidence = (element) => {
                if (!element) return false;
                if (element.matches(':checked')) return true;
                if (element.getAttribute('aria-checked') === 'true') return true;
                if (element.getAttribute('aria-selected') === 'true') return true;
                if (element.getAttribute('data-state') === 'checked') return true;
                const nested = element.querySelector('input[type="radio"], [role="radio"]');
                return Boolean(nested && (
                    nested.matches(':checked') ||
                    nested.getAttribute('aria-checked') === 'true' ||
                    nested.getAttribute('data-state') === 'checked'
                ));
            };
            const closeMenus = async () => {
                document.dispatchEvent(new KeyboardEvent('keydown', {
                    key: 'Escape', keyCode: 27, bubbles: true
                }));
                await sleep(350);
            };
            await closeMenus();
            let pill = null;
            for (let attempt = 0; attempt < 360; attempt++) {
                pill = document.querySelector('button.__composer-pill, button[aria-label*="選取 ChatGPT 模型"], button[aria-label*="Select ChatGPT model"]');
                if (pill && isVisible(pill)) break;
                await sleep(250);
            }
            if (!pill || !isVisible(pill)) {
                window.__switch_model_status = 'error: composer pill not found';
                return;
            }
            // React's composer control may attach its menu opener to the
            // pointer sequence.  These events only open the menu; all model
            // and slider selections remain verified below.
            pill.dispatchEvent(new PointerEvent('pointerdown', {
                bubbles: true, pointerType: 'mouse', isPrimary: true
            }));
            pill.dispatchEvent(new PointerEvent('pointerup', {
                bubbles: true, pointerType: 'mouse', isPrimary: true
            }));
            pill.click();
            await sleep(800);

            const radioCandidates = () => Array.from(document.querySelectorAll(
                '[role="menuitemradio"], [role="radio"], input[type="radio"]'
            ));
            const matchingRadio = () => radioCandidates().find((item) =>
                isVisibleOrOwned(item) && matchesTarget(item)
            );
            const radio = matchingRadio();
            if (radio) {
                radio.click();
                await sleep(500);
                const selected = radioCandidates().find((item) =>
                    matchesTarget(item) && hasCheckedEvidence(item)
                );
                if (!selected) {
                    window.__switch_model_status = 'error: model radio selection was not verified';
                    return;
                }
                await closeMenus();
                window.__switch_model_status = 'success:legacy_menu_v1';
                return;
            }

            const resolveReasoningControlBundle = __CONTROL_BUNDLE_RESOLVER__;
            let bundle = resolveReasoningControlBundle(target);
            let reasoningTriggerCount = 0;
            let reasoningOpenAttempts = 0;
            if (!bundle.found) {
                const triggers = Array.from(document.querySelectorAll(
                    '[aria-expanded], [role="menuitem"], button'
                )).filter((item) =>
                    isVisibleOrOwned(item) && item.getAttribute('role') !== 'slider' &&
                    /reasoning|推理強度|思考強度/i.test(labelValues(item).join(' '))
                );
                reasoningTriggerCount = triggers.length;
                for (const trigger of triggers) {
                    if (trigger.getAttribute('aria-expanded') === 'true') continue;
                    reasoningOpenAttempts += 1;
                    trigger.dispatchEvent(new MouseEvent('pointerenter', { bubbles: true }));
                    trigger.dispatchEvent(new MouseEvent('pointermove', { bubbles: true }));
                    trigger.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
                    trigger.click();
                    await sleep(700);
                    bundle = resolveReasoningControlBundle(target);
                    if (bundle.found) break;
                }
            }
            if (bundle.found) {
                if (bundle.bundle_error) {
                    window.__switch_model_status = 'error: ' + bundle.bundle_error;
                    return;
                }
                window.__switch_model_status = 'slider_ready';
                return;
            }

            const visited = new Set();
            for (let depth = 0; depth < 6; depth++) {
                const all = Array.from(document.querySelectorAll(
                    '[role="menuitem"], [role="menuitemradio"]'
                ));
                const leaves = all.filter((item) => item.getAttribute('aria-haspopup') !== 'menu');
                const match = leaves.find((item) =>
                    isVisibleOrOwned(item) && matchesTarget(item)
                );
                if (match) {
                    match.click();
                    await sleep(500);
                    const verified = Array.from(document.querySelectorAll(
                        '[role="menuitem"], [role="menuitemradio"], [role="option"]'
                    )).some((item) => matchesTarget(item) && hasCheckedEvidence(item));
                    if (!verified) {
                        window.__switch_model_status = 'error: legacy menu selection was not verified';
                        return;
                    }
                    await closeMenus();
                    window.__switch_model_status = 'success:legacy_menu_v1';
                    return;
                }
                const triggers = all.filter((item) => item.getAttribute('aria-haspopup') === 'menu');
                const trigger = triggers.find((item) => {
                    const key = canonical(labelOf(item));
                    return key && !visited.has(key);
                });
                if (!trigger) break;
                visited.add(canonical(labelOf(trigger)));
                trigger.dispatchEvent(new MouseEvent('pointerenter', { bubbles: true }));
                trigger.dispatchEvent(new MouseEvent('pointermove', { bubbles: true }));
                trigger.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
                trigger.click();
                await sleep(750);
            }
            await closeMenus();
            window.__switch_model_status = 'error: model not found in verified selectors' +
                ' (radios=' + radioCandidates().length +
                ', slider=' + (bundle.found ? 1 : 0) +
                ', reasoning_triggers=' + reasoningTriggerCount +
                ', reasoning_attempts=' + reasoningOpenAttempts + ')';
        } catch (error) {
            window.__switch_model_status = 'error: ' + error.message;
        }
    })();
    return true;
}"##;
    template.replace("__TARGET_MODEL__", target_json).replace(
        "__CONTROL_BUNDLE_RESOLVER__",
        chatgpt_reasoning_control_bundle_resolver_js(),
    )
}

fn build_chatgpt_slider_state_script(target_json: &str) -> String {
    let mut template = r##"() => {
    const resolveReasoningControlBundle = __CONTROL_BUNDLE_RESOLVER__;
    return resolveReasoningControlBundle(__TARGET_MODEL__);
}"##
    .to_string();
    template = template.replace("__TARGET_MODEL__", target_json);
    template.replace(
        "__CONTROL_BUNDLE_RESOLVER__",
        chatgpt_reasoning_control_bundle_resolver_js(),
    )
}

fn parse_chatgpt_slider_state(value: &Value) -> Result<ChatGptSliderState, String> {
    if value.get("found").and_then(Value::as_bool) != Some(true) {
        return Err("reasoning slider disappeared".to_string());
    }
    if let Some(error) = value.get("bundle_error").and_then(Value::as_str) {
        return Err(format!("Model switch failed: {}", error));
    }
    let marker_present = value
        .get("marker_present")
        .and_then(Value::as_bool)
        .ok_or_else(|| "reasoning slider marker evidence is unavailable".to_string())?;
    let marker_count = value
        .get("marker_count")
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| "reasoning slider marker count is unavailable".to_string())?;
    let role_evidence = value
        .get("role_evidence")
        .and_then(Value::as_str)
        .ok_or_else(|| "reasoning slider role evidence is unavailable".to_string())
        .and_then(ChatGptRoleEvidence::from_projection)?;
    let state_owner_relation = match value.get("state_owner_relation") {
        Some(Value::String(relation)) => {
            Some(ChatGptStateOwnerRelation::from_projection(relation)?)
        }
        None | Some(Value::Null) if !marker_present => None,
        None | Some(Value::Null) => {
            return Err("reasoning slider state owner relation is unavailable".to_string());
        }
        Some(_) => return Err("reasoning slider state owner relation is invalid".to_string()),
    };
    let focus_owner_relation = match value.get("focus_owner_relation") {
        Some(Value::String(relation)) => {
            Some(ChatGptFocusOwnerRelation::from_projection(relation)?)
        }
        None | Some(Value::Null) if !marker_present => None,
        None | Some(Value::Null) => {
            return Err("reasoning slider focus owner relation is unavailable".to_string());
        }
        Some(_) => return Err("reasoning slider focus owner relation is invalid".to_string()),
    };
    let min = value
        .get("min")
        .and_then(Value::as_i64)
        .ok_or_else(|| "reasoning slider minimum is unavailable".to_string())?;
    let max = value
        .get("max")
        .and_then(Value::as_i64)
        .ok_or_else(|| "reasoning slider maximum is unavailable".to_string())?;
    let now = value
        .get("now")
        .and_then(Value::as_i64)
        .ok_or_else(|| "reasoning slider value is unavailable".to_string())?;
    let span = max - min + 1;
    if min < 0
        || max < min
        || !(MIN_LABELED_DOMAIN_SPAN..=MAX_LABELED_DOMAIN_SPAN).contains(&span)
        || now < min
        || now > max
    {
        return Err(format!(
            "reasoning slider domain span {} is outside the supported {}-{} range",
            span, MIN_LABELED_DOMAIN_SPAN, MAX_LABELED_DOMAIN_SPAN
        ));
    }
    if value.get("focused").and_then(Value::as_bool) != Some(true) {
        return Err("reasoning slider could not be focused".to_string());
    }
    let optional_integer = |key: &str| -> Result<Option<i64>, String> {
        match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(raw) => raw
                .as_i64()
                .map(Some)
                .ok_or_else(|| format!("reasoning slider {} is not an integer", key)),
        }
    };
    let semantic_effort = match value.get("semantic_effort") {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let label = raw
                .as_str()
                .ok_or_else(|| "reasoning slider semantic effort is invalid".to_string())?;
            Some(
                ReasoningEffort::from_label(label)
                    .ok_or_else(|| "reasoning slider semantic effort is unknown".to_string())?,
            )
        }
    };
    let focused = value
        .get("focused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tick_count = optional_integer("tick_count")?;
    let lock_map_present = value
        .get("lock_map_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let locked_positions = match value.get("locked_positions") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => entries
            .iter()
            .map(|entry| {
                entry
                    .as_i64()
                    .ok_or_else(|| "reasoning slider locked position is not an integer".to_string())
            })
            .collect::<Result<Vec<i64>, String>>()?,
        Some(_) => {
            return Err("reasoning slider locked positions are invalid".to_string());
        }
    };
    Ok(ChatGptSliderState {
        min,
        max,
        now,
        matched: value
            .get("matched")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        announcement_present: value
            .get("announcement_present")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        focused,
        marker_present,
        marker_count,
        role_slider: role_evidence == ChatGptRoleEvidence::Slider,
        state_owner_relation,
        focus_owner_relation,
        role_evidence,
        ordinal_present: value
            .get("ordinal_present")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ordinal_current: optional_integer("ordinal_current")?,
        ordinal_total: optional_integer("ordinal_total")?,
        ordinal_consistent: value
            .get("ordinal_consistent")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ordinal_conflict: value
            .get("ordinal_conflict")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        semantic_effort,
        semantic_conflict: value
            .get("semantic_conflict")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        tick_count,
        lock_map_present,
        locked_positions,
        current_locked: value
            .get("current_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        semantic_unknown: value
            .get("semantic_unknown")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn read_chatgpt_slider_state(
    config_path: &str,
    target_json: &str,
) -> Result<ChatGptSliderState, String> {
    let response = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": build_chatgpt_slider_state_script(target_json)
        }),
    )?;
    let value = parse_script_result(&response)?;
    parse_chatgpt_slider_state(&value)
}

fn press_provider_key(config_path: &str, key: &str) -> Result<(), String> {
    call_mcp_tool(
        config_path,
        "press_key",
        serde_json::json!({
            "key": key,
            "includeSnapshot": false
        }),
    )?;
    Ok(())
}

fn build_chatgpt_reopen_slider_script() -> String {
    let template = r##"() => {
    window.__reopen_model_status = 'pending';
    (async () => {
        try {
            const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
            const isVisible = (element) => {
                if (!element) return false;
                const style = window.getComputedStyle(element);
                const rect = element.getBoundingClientRect();
                return style.display !== 'none' && style.visibility !== 'hidden' &&
                    style.opacity !== '0' && rect.width > 0 && rect.height > 0;
            };
            const resolveReasoningControlBundle = __CONTROL_BUNDLE_RESOLVER__;
            let pill = null;
            for (let attempt = 0; attempt < 360; attempt++) {
                pill = document.querySelector('button.__composer-pill, button[aria-label*="選取 ChatGPT 模型"], button[aria-label*="Select ChatGPT model"]');
                if (pill && isVisible(pill)) break;
                await sleep(250);
            }
            if (!pill || !isVisible(pill)) {
                window.__reopen_model_status = 'error: composer pill not found';
                return;
            }
            pill.dispatchEvent(new PointerEvent('pointerdown', {
                bubbles: true, pointerType: 'mouse', isPrimary: true
            }));
            pill.dispatchEvent(new PointerEvent('pointerup', {
                bubbles: true, pointerType: 'mouse', isPrimary: true
            }));
            pill.click();
            for (let attempt = 0; attempt < 360; attempt++) {
                const bundle = resolveReasoningControlBundle(null);
                if (bundle.found) {
                    if (bundle.bundle_error) {
                        window.__reopen_model_status = 'error: ' + bundle.bundle_error;
                        return;
                    }
                    window.__reopen_model_status = 'success';
                    return;
                }
                await sleep(250);
            }
            window.__reopen_model_status = 'error: reasoning slider did not reopen';
        } catch (error) {
            window.__reopen_model_status = 'error: ' + error.message;
        }
    })();
    return true;
}"##;
    template.replace(
        "__CONTROL_BUNDLE_RESOLVER__",
        chatgpt_reasoning_control_bundle_resolver_js(),
    )
}

fn reopen_chatgpt_slider(config_path: &str) -> Result<(), String> {
    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": build_chatgpt_reopen_slider_script() }),
    )?;
    if !parse_script_result(&start_res)?.as_bool().unwrap_or(false) {
        return Err("Model switch failed: could not reopen reasoning slider".to_string());
    }

    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 600 {
        thread::sleep(Duration::from_millis(200));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": "() => window.__reopen_model_status || 'pending'" }),
        )?;
        if let Some(value) = parse_script_result(&check_res)
            .ok()
            .and_then(|parsed| parsed.as_str().map(str::to_string))
        {
            status = value;
        }
        wait_cycles += 1;
    }
    if status != "success" {
        return Err(format!(
            "Model switch failed: reasoning slider reopen status {}",
            status
        ));
    }
    Ok(())
}

/// Bounded stability window used after the target position was reached.
const SELECTION_STABILITY_MAX_READS: usize = 5;

/// Minimal page surface the label-driven selector needs. Production uses the
/// MCP-backed page below; tests drive the same algorithm with a simulated
/// page so movement, lock and drift rules are covered without a browser.
trait ChatGptSliderPage {
    fn read_slider(&mut self) -> Result<ChatGptSliderState, String>;
    fn press_key(&mut self, key: &str) -> Result<(), String>;
    fn reopen_slider(&mut self) -> Result<(), String>;
    fn settle(&mut self);
}

struct LiveChatGptSliderPage<'a> {
    config_path: &'a str,
    target_json: &'a str,
}

impl ChatGptSliderPage for LiveChatGptSliderPage<'_> {
    fn read_slider(&mut self) -> Result<ChatGptSliderState, String> {
        read_chatgpt_slider_state(self.config_path, self.target_json)
    }

    fn press_key(&mut self, key: &str) -> Result<(), String> {
        press_provider_key(self.config_path, key)
    }

    fn reopen_slider(&mut self) -> Result<(), String> {
        reopen_chatgpt_slider(self.config_path)
    }

    fn settle(&mut self) {
        thread::sleep(Duration::from_millis(500));
    }
}

/// Every read the selector acts on must carry an announcement, and the read
/// must describe a legal labeled ordered domain. Unknown labels are skippable
/// but never selectable (plan step 4).
fn observe_visited_position(
    ledger: &mut ChatGptLabeledPositionLedger,
    state: &ChatGptSliderState,
) -> Result<(), String> {
    if !state.announcement_present {
        return Err(
            "Model switch failed: reasoning slider announcement was not verified".to_string(),
        );
    }
    ledger.observe(state)
}

fn label_matches_target(state: &ChatGptSliderState, target: ReasoningEffort) -> bool {
    state.matched
        && state.semantic_effort == Some(target)
        && !state.semantic_unknown
        && !state.current_locked
}

/// Re-reads the slider (which re-focuses the thumb, F1), presses one key and
/// reads again. Callers validate the exact +/-1 transition.
fn press_slider_key_and_read(
    page: &mut impl ChatGptSliderPage,
    ledger: &mut ChatGptLabeledPositionLedger,
    key: &str,
) -> Result<ChatGptSliderState, String> {
    let focus_read = page.read_slider()?;
    observe_visited_position(ledger, &focus_read)?;
    page.press_key(key)?;
    page.settle();
    let next = page.read_slider()?;
    observe_visited_position(ledger, &next)?;
    Ok(next)
}

/// Walks the slider to the labeled position whose direct label equals `target`
/// and returns the read that carried the match. Movement is label-driven: the
/// domain size only bounds the walk, it never maps a label to an index.
fn walk_chatgpt_labeled_domain(
    page: &mut impl ChatGptSliderPage,
    target: ReasoningEffort,
    ledger: &mut ChatGptLabeledPositionLedger,
    mut state: ChatGptSliderState,
) -> Result<ChatGptSliderState, String> {
    observe_visited_position(ledger, &state)?;

    // Step 1: reach `min`. A locked starting position is allowed (F-05);
    // ArrowLeft still leaves it.
    let mut left_steps = 0usize;
    while state.now > state.min {
        if left_steps >= usize::try_from(MAX_LABELED_DOMAIN_SPAN).unwrap_or(8) {
            return Err(
                "Model switch failed: reasoning slider did not reach its minimum".to_string(),
            );
        }
        let previous = state;
        let next = press_slider_key_and_read(page, ledger, "ArrowLeft")?;
        if next.now != previous.now - 1 {
            return Err(
                "Model switch failed: reasoning slider left movement was not exactly one state"
                    .to_string(),
            );
        }
        state = next;
        left_steps += 1;
    }

    // Step 2: the minimum itself may already carry the target (R3).
    if label_matches_target(&state, target) {
        return Ok(state);
    }

    // Step 3: walk right, never entering a locked position.
    loop {
        if state.now >= state.max {
            return Err(
                "Model switch failed: reasoning target was not found in the labeled domain"
                    .to_string(),
            );
        }
        if state.lock_map_present && state.locked_positions.contains(&(state.now + 1)) {
            return Err(
                "Model switch failed: reasoning target is not in the unlocked slider domain"
                    .to_string(),
            );
        }
        let previous = state;
        let next = press_slider_key_and_read(page, ledger, "ArrowRight")?;
        if next.now != previous.now + 1 {
            return Err(
                "Model switch failed: reasoning slider right movement was not exactly one state"
                    .to_string(),
            );
        }
        if next.current_locked {
            return Err(
                "Model switch failed: reasoning slider reached a locked position".to_string(),
            );
        }
        state = next;
        if label_matches_target(&state, target) {
            return Ok(state);
        }
    }
}

fn select_chatgpt_labeled_ordered_control(
    page: &mut impl ChatGptSliderPage,
    target: ReasoningEffort,
    state: ChatGptSliderState,
) -> Result<ModelSelectionOutcome, String> {
    let mut ledger = ChatGptLabeledPositionLedger::default();
    let mut hit = walk_chatgpt_labeled_domain(page, target, &mut ledger, state)?;

    // Step 6: bounded stability window. The page may re-render its span
    // between reads (F2), so only the value, the direct label and the lock
    // state must agree; every individual read still validates its own domain.
    let mut stable = false;
    let mut relocated = false;
    let mut previous: Option<ChatGptSliderState> = None;
    for _ in 0..SELECTION_STABILITY_MAX_READS {
        let read = page.read_slider()?;
        observe_visited_position(&mut ledger, &read)?;
        if read.now != hit.now || !label_matches_target(&read, target) {
            if relocated {
                return Err(
                    "Model switch failed: reasoning slider target was not stable across reads"
                        .to_string(),
                );
            }
            relocated = true;
            // Re-anchor by label, not by value: a re-render may shift the
            // window (F2) so the same position can carry a different value.
            hit = walk_chatgpt_labeled_domain(page, target, &mut ledger, read)?;
            previous = Some(hit.clone());
            continue;
        }
        if let Some(last) = previous
            && last.same_target_observation(&read)
            && (last.min != read.min || last.max != read.max || last.same_observable_state(&read))
        {
            stable = true;
            break;
        }
        previous = Some(read);
    }
    if !stable {
        return Err(
            "Model switch failed: reasoning slider target was not stable across reads".to_string(),
        );
    }

    // Step 7: close and reopen the menu; the labeled position must persist.
    page.press_key("Escape")?;
    page.settle();
    page.reopen_slider()?;
    let mut reopen_stable = false;
    let mut reopen_previous: Option<ChatGptSliderState> = None;
    for _ in 0..SELECTION_STABILITY_MAX_READS {
        let read = page.read_slider()?;
        observe_visited_position(&mut ledger, &read)?;
        if read.now != hit.now || !label_matches_target(&read, target) {
            return Err(
                "Model switch failed: reasoning slider target did not persist after reopen"
                    .to_string(),
            );
        }
        if let Some(last) = reopen_previous
            && last.same_target_observation(&read)
            && (last.min != read.min || last.max != read.max || last.same_observable_state(&read))
        {
            reopen_stable = true;
            break;
        }
        reopen_previous = Some(read);
    }
    if !reopen_stable {
        return Err(
            "Model switch failed: reopened reasoning slider target was not stable".to_string(),
        );
    }
    page.press_key("Escape")?;

    // Step 8: the receipt counts only reads taken in the exact window that
    // carried the accepted selection (B-01); the hit read is one of them.
    let direct_semantic_count = ledger.window_count(hit.min, hit.max);
    Ok(ModelSelectionOutcome {
        contract: ModelSelectionContract::ReasoningLabeledOrderedControlV4,
        evidence: ModelSelectionEvidence::LabeledEffortPositionMapV1,
        direct_semantic_count: Some(direct_semantic_count),
        position_count: u8::try_from(hit.span()).ok(),
    })
}

/// Best-effort menu cleanup after a failed model selection. The failed
/// receipt is already written by the caller; this helper only closes the menu,
/// reports warnings, and never changes the original failure semantics.
fn best_effort_close_reasoning_menu(config_path: &str, target_json: &str) {
    let mut page = LiveChatGptSliderPage {
        config_path,
        target_json,
    };
    match page.read_slider() {
        Ok(mut state) => {
            let max_steps =
                usize::try_from(state.span().clamp(1, MAX_LABELED_DOMAIN_SPAN)).unwrap_or(1);
            let mut steps = 0usize;
            while state.current_locked && steps < max_steps {
                let before = state.now;
                if let Err(error) = page.press_key("ArrowLeft") {
                    eprintln!(
                        "Warning: reasoning slider cleanup key press failed: {}",
                        error
                    );
                    break;
                }
                page.settle();
                match page.read_slider() {
                    Ok(next) => {
                        if next.now >= before {
                            break;
                        }
                        state = next;
                    }
                    Err(error) => {
                        eprintln!(
                            "Warning: reasoning slider cleanup re-read failed: {}",
                            error
                        );
                        break;
                    }
                }
                steps += 1;
            }
        }
        Err(error) => {
            eprintln!(
                "Warning: reasoning slider cleanup could not re-read the slider: {}",
                error
            );
        }
    }
    if let Err(error) = page.press_key("Escape") {
        eprintln!(
            "Warning: reasoning slider cleanup could not close the menu: {}",
            error
        );
    }
}

#[allow(clippy::needless_borrow)]
fn select_chatgpt_accessible_label(
    config_path: &str,
    target_json: &str,
    mut state: ChatGptSliderState,
) -> Result<ModelSelectionOutcome, String> {
    if !state.announcement_present {
        return Err(
            "Model switch failed: reasoning slider announcement was not verified".to_string(),
        );
    }
    if state.semantic_conflict {
        return Err("Model switch failed: reasoning slider semantic labels conflict".to_string());
    }

    let left_attempts = (state.max - state.min + 1) as usize;
    for _ in 0..=left_attempts {
        if state.now == state.min {
            break;
        }
        press_provider_key(&config_path, "ArrowLeft")?;
        thread::sleep(Duration::from_millis(500));
        state = read_chatgpt_slider_state(config_path, target_json)?;
    }
    if state.now != state.min {
        return Err("Model switch failed: reasoning slider did not reach its minimum".to_string());
    }

    loop {
        if state.matched {
            let verified = read_chatgpt_slider_state(config_path, target_json)?;
            if verified.now == state.now && verified.matched && !verified.semantic_conflict {
                press_provider_key(&config_path, "Escape")?;
                return Ok(ModelSelectionOutcome {
                    contract: ModelSelectionContract::ReasoningSliderV1,
                    evidence: ModelSelectionEvidence::AccessibleLabelV1,
                    direct_semantic_count: None,
                    position_count: None,
                });
            }
            state = verified;
        }
        if state.now >= state.max {
            break;
        }
        let previous = state.now;
        press_provider_key(&config_path, "ArrowRight")?;
        thread::sleep(Duration::from_millis(500));
        state = read_chatgpt_slider_state(config_path, target_json)?;
        if state.now <= previous {
            return Err("Model switch failed: reasoning slider did not advance".to_string());
        }
    }
    Err("Model switch failed: reasoning target was not found in slider announcement".to_string())
}

/// Switch the selected provider to the specified model. The page must already be
/// loaded and logged in. `model` is matched case- and punctuation-insensitively.
fn switch_model(
    config_path: &str,
    provider: Provider,
    model: &str,
    verbose: bool,
) -> Result<ModelSelectionOutcome, String> {
    if model.trim().is_empty() {
        return Err("Empty model name".to_string());
    }
    let target_json = serde_json::to_string(model.trim())
        .map_err(|e| format!("Failed to serialize model name: {}", e))?;

    if verbose {
        println!(
            "Switching {} model to '{}'...",
            provider.display_name(),
            model.trim()
        );
    }

    let js = match provider {
        Provider::ChatGpt => build_chatgpt_model_selection_script(&target_json),
        Provider::Gemini => {
            let template = r#"() => {
                const module = undefined;
                __GEMINI_MODEL_SELECTOR_JS__
                window.__switch_model_status = 'pending';
                (async () => {
                    try {
                        window.__switch_model_status = await selectGeminiMode(__TARGET_MODEL__);
                    } catch (e) {
                        window.__switch_model_status = 'error: ' + (e && e.message ? e.message : String(e));
                    }
                })();
                return true;
            }"#;
            template
                .replace(
                    "__GEMINI_MODEL_SELECTOR_JS__",
                    include_str!("gemini_model_selector.js"),
                )
                .replace("__TARGET_MODEL__", &target_json)
        }
        Provider::Claude => {
            let template = r#"() => {
                window.__switch_model_status = 'pending';
                (async () => {
                    try {
                        const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
                        const norm = (s) => (s || '').toLowerCase().replace(/[\s.\-_]/g, '');
                        const labelOf = (el) => ((el.innerText || el.textContent || '').split('\n')[0] || '').trim();
                        const target = norm(__TARGET_MODEL__);
                        if (!target) { window.__switch_model_status = 'error: empty target'; return; }
                        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
                        await sleep(300);
                        let trigger = document.querySelector('[data-testid="model-selector-dropdown"]');
                        if (!trigger) {
                            trigger = Array.from(document.querySelectorAll('button')).find((button) => {
                                const popup = button.getAttribute('aria-haspopup');
                                if (popup !== 'menu' && popup !== 'listbox') return false;
                                const label = [button.getAttribute('aria-label'), button.textContent].filter(Boolean).join(' ');
                                return /model|claude|opus|sonnet|haiku|fable/i.test(label);
                            });
                        }
                        if (!trigger) { window.__switch_model_status = 'error: Claude model selector not found'; return; }
                        trigger.click();
                        await sleep(800);
                        const visited = new Set();
                        let clicked = false;
                        let chosen = '';
                        for (let depth = 0; depth < 4 && !clicked; depth++) {
                            const items = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"], [role="menuitemradio"]'));
                            const leaves = items.filter((it) => it.getAttribute('aria-haspopup') !== 'menu');
                            let match = leaves.find((it) => norm(labelOf(it)) === target);
                            if (!match) match = leaves.find((it) => norm(labelOf(it)).startsWith(target));
                            if (match) {
                                match.click();
                                clicked = true;
                                chosen = labelOf(match);
                                break;
                            }
                            const trigs = items.filter((it) => it.getAttribute('aria-haspopup') === 'menu');
                            const trig = trigs.find((it) => !visited.has(norm(it.innerText)));
                            if (!trig) break;
                            visited.add(norm(trig.innerText));
                            trig.dispatchEvent(new MouseEvent('pointerenter', { bubbles: true }));
                            trig.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
                            trig.click();
                            await sleep(700);
                        }
                        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
                        if (!clicked) {
                            window.__switch_model_status = 'error: model not found in menu';
                            return;
                        }
                        await sleep(400);
                        window.__switch_model_status = 'success:' + chosen;
                    } catch (e) {
                        window.__switch_model_status = 'error: ' + e.message;
                    }
                })();
                return true;
            }"#;
            template.replace("__TARGET_MODEL__", &target_json)
        }
    };

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate model switch script".to_string());
    }

    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 600 {
        thread::sleep(Duration::from_millis(200));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": "() => window.__switch_model_status || 'pending'" }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|r| r.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(format!("Model switch failed: {}", status));
    }
    if status == "pending" {
        return Err("Timed out waiting for model switch".to_string());
    }

    let outcome = if provider == Provider::ChatGpt {
        if status == "slider_ready" {
            let state = read_chatgpt_slider_state(config_path, &target_json)?;
            if state.requires_bounded_ordinal() {
                let target = ReasoningEffort::from_label(model.trim()).ok_or_else(|| {
                    "Model switch failed: reasoning target has no bounded ordinal mapping"
                        .to_string()
                })?;
                select_chatgpt_labeled_ordered_control(
                    &mut LiveChatGptSliderPage {
                        config_path,
                        target_json: &target_json,
                    },
                    target,
                    state,
                )?
            } else {
                select_chatgpt_accessible_label(config_path, &target_json, state)?
            }
        } else if status == "success:legacy_menu_v1" {
            ModelSelectionOutcome {
                contract: ModelSelectionContract::LegacyMenuV1,
                evidence: ModelSelectionEvidence::CheckedStateV1,
                direct_semantic_count: None,
                position_count: None,
            }
        } else {
            return Err("Model switch failed: selector contract was not verified".to_string());
        }
    } else if provider == Provider::Gemini {
        if status == "success:gemini_mode_menu_v1" {
            ModelSelectionOutcome {
                contract: ModelSelectionContract::GeminiModeMenuV1,
                evidence: ModelSelectionEvidence::GeminiMenuCheckedV1,
                direct_semantic_count: None,
                position_count: None,
            }
        } else {
            return Err(
                "Model switch failed: Gemini mode menu contract was not verified".to_string(),
            );
        }
    } else {
        ModelSelectionOutcome {
            contract: ModelSelectionContract::LegacyMenuV1,
            evidence: ModelSelectionEvidence::CheckedStateV1,
            direct_semantic_count: None,
            position_count: None,
        }
    };

    if verbose {
        println!("Model switched successfully ({})", status);
    }

    // Give the UI a moment to settle after switching models
    thread::sleep(Duration::from_millis(500));

    Ok(outcome)
}

fn run_gemini_image_tool_check(config_path: &str, enable_if_needed: bool) -> Result<(), String> {
    let action = if enable_if_needed {
        r#"ensureImageToolSelected(document)"#
    } else {
        r#"Promise.resolve(verifyImageToolSelected(document))"#
    };
    let js = format!(
        r#"() => {{
            const module = undefined;
            {}
            window.__ask_bridge_gemini_image_tool_status_v1 = 'pending';
            (async () => {{
                try {{
                    const result = await {};
                    window.__ask_bridge_gemini_image_tool_status_v1 = result && result.ok
                        ? 'success:' + String(result.status || 'verified')
                        : 'error:' + String((result && result.reason) || 'verification_failed');
                }} catch (_) {{
                    window.__ask_bridge_gemini_image_tool_status_v1 = 'error:verification_exception';
                }}
            }})();
            return true;
        }}"#,
        include_str!("gemini_image_mode.js"),
        action
    );
    let start = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({"function": js}),
    )?;
    if !parse_script_result(&start)?.as_bool().unwrap_or(false) {
        return Err("Gemini image tool verification did not start".to_string());
    }

    for _ in 0..80 {
        thread::sleep(Duration::from_millis(100));
        let probe = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__ask_bridge_gemini_image_tool_status_v1 || 'pending'"
            }),
        )?;
        let status = parse_script_result(&probe)?
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| "pending".to_string());
        if status == "pending" {
            continue;
        }
        if status.starts_with("success:") {
            return Ok(());
        }
        return Err(format!("Gemini image tool verification failed ({status})"));
    }
    Err("Gemini image tool verification timed out".to_string())
}

/// ChatGPT splits its composer into "Chat" and "Work" modes. ask-bridge targets
/// Chat, so switch back when the home composer is left in Work mode. Any
/// unrecognised toggle shape is left untouched and the current composer is used.
fn chatgpt_chat_mode_script() -> &'static str {
    r#"async () => {
        const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
        const isChatMode = () => document.querySelector('form[data-chatgpt-composer]') !== null;
        const findModeGroup = () => Array.from(document.querySelectorAll('[role="group"]'))
            .find((group) => group.querySelectorAll(':scope > button[aria-pressed]').length === 2);

        if (isChatMode()) return { status: 'chat' };

        const group = findModeGroup();
        if (!group) return { status: 'unavailable' };

        const buttons = Array.from(group.querySelectorAll(':scope > button[aria-pressed]'));
        const chatButton = buttons.find((button) =>
            /^(chat|對話|对话|チャット|채팅)$/i.test((button.innerText || button.textContent || '').trim())
        ) || buttons[0];
        chatButton.click();

        for (let attempt = 0; attempt < 40; attempt += 1) {
            await sleep(125);
            if (isChatMode()) return { status: 'switched' };
        }
        return { status: 'failed', pressed: chatButton.getAttribute('aria-pressed') };
    }"#
}

fn ensure_chatgpt_chat_mode(config_path: &str, verbose: bool) -> Result<(), String> {
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": chatgpt_chat_mode_script() }),
    )?;
    let parsed = parse_script_result(&res)?;
    match parsed.get("status").and_then(|status| status.as_str()) {
        Some("chat") => Ok(()),
        Some("switched") => {
            if verbose {
                println!("Switched ChatGPT composer from Work to Chat mode.");
            }
            Ok(())
        }
        Some("unavailable") => {
            if verbose {
                println!(
                    "ChatGPT Chat/Work mode toggle not found; continuing with the current composer."
                );
            }
            Ok(())
        }
        _ => Err(format!(
            "Failed to switch ChatGPT composer to Chat mode: {}",
            parsed
        )),
    }
}

fn wait_for_submit_status(config_path: &str) -> Result<String, String> {
    let mut wait_cycles = 0;
    let mut status = String::from("pending");

    // Page-side submission scripts may wait up to 15s for ChatGPT/Gemini to
    // enable the send button, so keep this host-side polling window longer.
    while status == "pending" && wait_cycles < 180 {
        thread::sleep(Duration::from_millis(100));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__submit_status || 'pending'"
            }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|str_ref| str_ref.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(status);
    }

    if status == "pending" {
        return Err("Timed out waiting for send button to activate and submit".to_string());
    }

    Ok(status)
}

fn wait_for_chatgpt_submit_status(config_path: &str) -> Result<String, PromptSubmissionFailure> {
    let mut status = String::from("pending");
    let deadline = McpOperationDeadline::from_timeout(Duration::from_secs(100))
        .map_err(PromptSubmissionFailure::unknown)?;

    // The page verifier allows 90 seconds for ChatGPT to materialize a large
    // prompt with attachments. Leave a small margin for the final status poll.
    while status == "pending" && Instant::now() < deadline.expires_at {
        thread::sleep(Duration::from_millis(500));
        let check_res = call_mcp_tool_with_deadline(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__submit_status || 'pending'"
            }),
            Some(deadline),
        )
        .map_err(PromptSubmissionFailure::unknown)?;
        if let Some(next_status) = parse_script_result(&check_res)
            .ok()
            .and_then(|parsed| parsed.as_str().map(str::to_string))
        {
            status = next_status;
        }
    }

    if let Some(message) = status.strip_prefix("safe:") {
        return Err(PromptSubmissionFailure::safe(message.trim()));
    }
    if let Some(message) = status.strip_prefix("provider_rejected:") {
        return Err(PromptSubmissionFailure::provider_rejected(message.trim()));
    }
    if let Some(message) = status.strip_prefix("unknown:") {
        return Err(PromptSubmissionFailure::unknown(message.trim()));
    }
    if let Some(message) = status.strip_prefix("error:") {
        // Legacy/unclassified page status is fail-closed because the click
        // may already have happened.
        return Err(PromptSubmissionFailure::unknown(message.trim()));
    }

    if status == "pending" {
        return Err(PromptSubmissionFailure::unknown(
            "Timed out waiting for ChatGPT to render the submitted prompt",
        ));
    }

    Ok(status)
}

fn focus_and_clear_composer(config_path: &str, provider: Provider) -> Result<(), String> {
    let js = r#"() => {
            const composerSelectors = __COMPOSER_SELECTORS__;
            const el = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
            if (!el) {
                return { ok: false, error: 'composer not found' };
            }

            el.focus();
            try {
                const range = document.createRange();
                range.selectNodeContents(el);
                const sel = window.getSelection();
                sel.removeAllRanges();
                sel.addRange(range);
                document.execCommand('delete');
            } catch (e) {}

            const currentText = typeof el.value !== 'undefined' ? el.value : (el.innerText || el.textContent || '');
            if ((currentText || '').trim().length > 0) {
                if (typeof el.value !== 'undefined') {
                    el.value = '';
                    if (el._valueTracker) {
                        el._valueTracker.setValue('');
                    }
                } else {
                    el.innerHTML = '<p><br></p>';
                }
                el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward' }));
                el.dispatchEvent(new Event('change', { bubbles: true }));
            }

            el.focus();
            return { ok: true };
        }"#
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json());

    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let parsed = parse_script_result(&res)?;
    if parsed
        .get("ok")
        .and_then(|ok| ok.as_bool())
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(parsed
            .get("error")
            .and_then(|err| err.as_str())
            .unwrap_or("failed to focus and clear composer")
            .to_string())
    }
}

fn wait_for_chatgpt_agent_menu(config_path: &str) -> Result<(), String> {
    let js = r#"() => {
            const composerSelectors = __COMPOSER_SELECTORS__;
            const isVisible = (el) => {
                if (!el) return false;
                const style = window.getComputedStyle(el);
                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            };
            const composer = composerSelectors.map((selector) => document.querySelector(selector)).find(Boolean);
            const composerRect = composer ? composer.getBoundingClientRect() : null;
            const isNearComposer = (el) => {
                if (!composerRect) return true;
                const rect = el.getBoundingClientRect();
                const itemCenterX = (rect.left + rect.right) / 2;
                const composerCenterX = (composerRect.left + composerRect.right) / 2;
                const maxHorizontalDistance = Math.max(500, composerRect.width);
                return Math.abs(itemCenterX - composerCenterX) <= maxHorizontalDistance &&
                    Math.abs(rect.top - composerRect.bottom) <= 500;
            };
            const items = Array.from(document.querySelectorAll(
                '.popover .__menu-item, [class*="popover"] .__menu-item, [role="menuitem"], [role="option"], [cmdk-item]'
            ))
                .filter((el) => isVisible(el) && isNearComposer(el))
                .map((el) => (el.innerText || el.textContent || '').trim())
                .filter(Boolean);

            return { ok: items.length > 0, items: items.slice(0, 5) };
        }"#
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    );

    let mut last_state = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(125));
        let res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        let parsed = parse_script_result(&res)?;
        if parsed
            .get("ok")
            .and_then(|ok| ok.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        last_state = parsed.to_string();
    }

    Err(format!(
        "Timed out waiting for ChatGPT agent menu after typing mention ({})",
        last_state
    ))
}

fn wait_for_chatgpt_agent_selection(config_path: &str) -> Result<(), String> {
    let js = r#"() => {
            const composerSelectors = __COMPOSER_SELECTORS__;
            const composer = composerSelectors.map((selector) => document.querySelector(selector)).find(Boolean);
            if (!composer) {
                return { ok: false, error: 'composer not found' };
            }
            const agentPill = composer.querySelector(
                '[data-id="agent"], [data-system-hint-type="agent"], [data-symbol="ecosystemMention"], [data-inline-selection-pill][contenteditable="false"]'
            );
            return {
                ok: Boolean(agentPill),
                text: (composer.innerText || composer.textContent || '').trim(),
                keyword: agentPill ? (agentPill.getAttribute('data-keyword') || agentPill.textContent || '').trim() : ''
            };
        }"#
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    );

    let mut last_state = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(125));
        let res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        let parsed = parse_script_result(&res)?;
        if parsed
            .get("ok")
            .and_then(|ok| ok.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        last_state = parsed.to_string();
    }

    Err(format!(
        "Timed out waiting for ChatGPT agent selection after Tab ({})",
        last_state
    ))
}

fn submit_regular_prompt(
    config_path: &str,
    provider: Provider,
    prompt: &str,
    _verbose: bool,
) -> Result<String, String> {
    let prompt_json = serde_json::to_string(prompt)
        .map_err(|e| format!("Failed to serialize prompt text: {}", e))?;
    let set_and_submit_js = r#"() => {
            window.__submit_status = 'pending';
            (async () => {
                try {
                    const composerSelectors = __COMPOSER_SELECTORS__;
                    const sendSelectors = __SEND_SELECTORS__;
                    const el = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
                    if (!el) {
                        window.__submit_status = 'error: composer not found';
                        return;
                    }
                    el.focus();
                    
                    const value = __PROMPT__;
                    el.focus();
                    
                    try {
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    } catch (e) {}
                    
                    let pasted = false;
                    try {
                        const dataTransfer = new DataTransfer();
                        dataTransfer.setData('text/plain', value);
                        const event = new ClipboardEvent('paste', {
                            bubbles: true,
                            cancelable: true
                        });
                        Object.defineProperty(event, 'clipboardData', {
                            value: dataTransfer,
                            writable: false,
                            configurable: true
                        });
                        el.dispatchEvent(event);
                        
                        const currentText = typeof el.value !== 'undefined' ? el.value : el.textContent;
                        if (currentText && currentText.trim().length > 0) {
                            pasted = true;
                        }
                    } catch (e) {}
                    
                    if (!pasted) {
                        const success = document.execCommand('insertText', false, value);
                        if (!success) {
                            if (typeof el.value !== 'undefined') {
                                el.value = value;
                                if (el._valueTracker) {
                                    el._valueTracker.setValue('');
                                }
                            } else {
                                el.innerText = value;
                            }
                            el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: value }));
                            el.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                    }
                    
                    const isVisible = (el) => {
                        if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    };
                    const findAndClickSendButton = () => {
                        let btn = null;
                        for (const s of sendSelectors) {
                            btn = document.querySelector(s);
                            if (isVisible(btn)) break;
                        }
                        
                        if (btn && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') {
                            btn.click();
                            return { ok: true, clicked: true, buttonLabel: btn.getAttribute('aria-label') };
                        }
                        return null;
                    };
                    
                    let result = findAndClickSendButton();
                    if (result) {
                        window.__submit_status = 'success:' + JSON.stringify(result);
                        return;
                    }

                    for (let i = 0; i < 150; i++) {
                        await new Promise(r => setTimeout(r, 100));
                        result = findAndClickSendButton();
                        if (result) {
                            window.__submit_status = 'success:' + JSON.stringify(result);
                            return;
                        }
                    }
                    
                    window.__submit_status = 'error: Send button did not become active/enabled';
                } catch (e) {
                    window.__submit_status = 'error: ' + e.message;
                }
            })();
            return true;
        }"#
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
    .replace("__SEND_SELECTORS__", provider.send_button_selectors_json())
    .replace("__PROMPT__", &prompt_json);

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": set_and_submit_js
        }),
    )?;

    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate text entry and submission script".to_string());
    }

    wait_for_submit_status(config_path)
}

fn submit_chatgpt_agent_prompt(
    config_path: &str,
    parts: &ChatGptAgentPrompt<'_>,
    verbose: bool,
) -> Result<String, String> {
    if verbose {
        println!(
            "Selecting ChatGPT agent '{}' before submitting prompt...",
            parts.agent_mention
        );
    }

    focus_and_clear_composer(config_path, Provider::ChatGpt)?;
    call_mcp_tool(
        config_path,
        "type_text",
        serde_json::json!({
            "text": parts.agent_mention
        }),
    )?;
    wait_for_chatgpt_agent_menu(config_path)?;
    call_mcp_tool(
        config_path,
        "press_key",
        serde_json::json!({
            "key": "Tab",
            "includeSnapshot": false
        }),
    )?;
    wait_for_chatgpt_agent_selection(config_path)?;

    let body_json = serde_json::to_string(parts.body)
        .map_err(|e| format!("Failed to serialize prompt body: {}", e))?;
    let paste_and_submit_js = r#"() => {
            window.__submit_status = 'pending';
            (async () => {
                try {
                    const sendSelectors = __SEND_SELECTORS__;
                    const composerSelectors = __COMPOSER_SELECTORS__;
                    const el = composerSelectors.map((selector) => document.querySelector(selector)).find(Boolean);
                    if (!el) {
                        window.__submit_status = 'error: composer not found';
                        return;
                    }
                    const agentPill = el.querySelector(
                        '[data-id="agent"], [data-system-hint-type="agent"], [data-symbol="ecosystemMention"], [data-inline-selection-pill][contenteditable="false"]'
                    );
                    if (!agentPill) {
                        window.__submit_status = 'error: ChatGPT agent was not selected into the composer';
                        return;
                    }

                    const body = __BODY__;
                    const currentText = el.textContent || '';
                    const value = currentText && !/\s$/.test(currentText) ? ' ' + body : body;
                    el.focus();

                    try {
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        range.collapse(false);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    } catch (e) {}

                    let pasted = false;
                    try {
                        const dataTransfer = new DataTransfer();
                        dataTransfer.setData('text/plain', value);
                        const event = new ClipboardEvent('paste', {
                            bubbles: true,
                            cancelable: true
                        });
                        Object.defineProperty(event, 'clipboardData', {
                            value: dataTransfer,
                            writable: false,
                            configurable: true
                        });
                        el.dispatchEvent(event);
                        const afterPasteText = el.innerText || el.textContent || '';
                        pasted = afterPasteText.includes(body);
                    } catch (e) {}

                    if (!pasted) {
                        const success = document.execCommand('insertText', false, value);
                        if (!success) {
                            el.appendChild(document.createTextNode(value));
                            el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: value }));
                            el.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                    }

                    const afterText = el.innerText || el.textContent || '';
                    if (!afterText.includes(body)) {
                        window.__submit_status = 'error: prompt body was not pasted after ChatGPT agent selection';
                        return;
                    }

                    const isVisible = (el) => {
                        if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    };
                    const findAndClickSendButton = () => {
                        let btn = null;
                        for (const s of sendSelectors) {
                            btn = document.querySelector(s);
                            if (isVisible(btn)) break;
                        }
                        if (btn && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') {
                            btn.click();
                            return { ok: true, clicked: true, buttonLabel: btn.getAttribute('aria-label') };
                        }
                        return null;
                    };

                    let result = findAndClickSendButton();
                    if (result) {
                        window.__submit_status = 'success:' + JSON.stringify(result);
                        return;
                    }

                    for (let i = 0; i < 150; i++) {
                        await new Promise(r => setTimeout(r, 100));
                        result = findAndClickSendButton();
                        if (result) {
                            window.__submit_status = 'success:' + JSON.stringify(result);
                            return;
                        }
                    }

                    window.__submit_status = 'error: Send button did not become active/enabled';
                } catch (e) {
                    window.__submit_status = 'error: ' + e.message;
                }
            })();
            return true;
        }"#
    .replace(
        "__SEND_SELECTORS__",
        Provider::ChatGpt.send_button_selectors_json(),
    )
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    )
    .replace("__BODY__", &body_json);

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": paste_and_submit_js
        }),
    )?;
    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate ChatGPT agent prompt submission script".to_string());
    }

    wait_for_submit_status(config_path)
}

fn build_chatgpt_prompt_submission_script(prompt: &str) -> Result<String, String> {
    let prompt_json =
        serde_json::to_string(prompt).map_err(|_| "Failed to serialize prompt text".to_string())?;
    let user_selector_json = serde_json::to_string(Provider::ChatGpt.user_selector())
        .map_err(|_| "Failed to serialize ChatGPT user message selector".to_string())?;
    let send_selectors_json = Provider::ChatGpt.send_button_selectors_json();
    let echo_verifier = include_str!("chatgpt_prompt_echo_verifier.js");

    Ok(r#"() => {
        const prompt = __PROMPT__;
        const userSelector = __USER_SELECTOR__;
        const sendSelectors = __SEND_SELECTORS__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const stopSelectors = __STOP_SELECTORS__;
        const verifyPromptEcho = __PROMPT_ECHO_VERIFIER__;
        const backendFetchTimeoutMs = 8000;
        const normalize = (value) => String(value || '')
            .normalize('NFC')
            .replace(/[\u200B-\u200D\uFEFF]/g, '')
            .replace(/\s+/gu, ' ')
            .trim();
        const readText = (element) => typeof element.value === 'string'
            ? element.value
            : (element.innerText || element.textContent || '');
        const isVisibleAndEnabled = (element) => {
            if (!element || element.disabled || element.getAttribute('aria-disabled') === 'true') return false;
            const style = window.getComputedStyle(element);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
            const rect = element.getBoundingClientRect();
            return rect.width > 0 && rect.height > 0;
        };
        const isStopButton = (element) => stopSelectors.some((selector) => {
            try { return element.matches(selector); } catch (_) { return false; }
        });
        const providerFailurePattern = /(?:你提交的訊息太長|訊息太長|消息過長|message\s+(?:is\s+)?too\s+long|prompt\s+(?:is\s+)?too\s+long|content policy|內容政策|too many requests|太多要求|temporarily limited|暫時限制)/i;
        const providerFailureVisible = () => Array.from(document.querySelectorAll('[role="alert"]'))
            .filter(isVisibleAndEnabled)
            .some((element) => providerFailurePattern.test(String(element.innerText || element.textContent || '')));
        const baselineMessageIds = new Set(
            Array.from(document.querySelectorAll(userSelector))
                .flatMap((element) => (element.getAttribute('data-chatgpt-search-message-ids') || '')
                    .split(',')
                    .map((value) => value.trim())
                    .filter(Boolean))
        );
        const verifyBackendPromptEcho = async () => {
            const match = (window.location.pathname || '').match(/^\/c\/([^/?#]+)/);
            if (!match) return { status: 'no_conversation' };
            let token = window.__ask_bridge_backend_token_v1 || '';
            if (!token) {
                const sessionResponse = await fetch('/api/auth/session', { credentials: 'include' });
                if (!sessionResponse.ok) return { status: 'session_http_' + sessionResponse.status };
                const session = await sessionResponse.json();
                token = (session && session.accessToken) || '';
                if (!token) return { status: 'no_access_token' };
                window.__ask_bridge_backend_token_v1 = token;
            }
            const controller = new AbortController();
            const timer = setTimeout(() => controller.abort(), backendFetchTimeoutMs);
            try {
                const response = await fetch('/backend-api/conversation/' + match[1], {
                    credentials: 'include',
                    headers: { Authorization: 'Bearer ' + token },
                    signal: controller.signal
                });
                if (response.status === 401 || response.status === 403) {
                    window.__ask_bridge_backend_token_v1 = '';
                }
                if (!response.ok) return { status: 'conversation_http_' + response.status };
                const data = await response.json();
                const mapping = (data && data.mapping) || {};
                const chain = [];
                const seen = new Set();
                let nodeId = data && data.current_node;
                while (nodeId && mapping[nodeId] && !seen.has(nodeId)) {
                    seen.add(nodeId);
                    chain.push(mapping[nodeId]);
                    nodeId = mapping[nodeId].parent;
                }
                const userMessages = chain
                    .filter((node) => node && node.message)
                    .map((node) => node.message)
                    .filter((message) => message.author
                        && message.author.role === 'user'
                        && !message.author.name)
                    .sort((left, right) => (left.create_time || 0) - (right.create_time || 0));
                const latest = userMessages[userMessages.length - 1];
                if (!latest) return { status: 'no_user_message' };
                if (latest.id && baselineMessageIds.has(latest.id)) {
                    return { status: 'baseline_message', message_id: latest.id };
                }
                const parts = (latest.content && latest.content.parts) || [];
                const backendText = parts
                    .filter((part) => typeof part === 'string')
                    .join('\n');
                const echo = verifyPromptEcho(prompt, backendText);
                return {
                    status: 'ok',
                    verified: echo.verified,
                    message_id: latest.id || '',
                    echo
                };
            } catch (error) {
                return { status: 'error', reason: String((error && error.message) || error) };
            } finally {
                clearTimeout(timer);
            }
        };
        const expectedText = normalize(prompt);
        const composer = composerSelectors.map((selector) => document.querySelector(selector)).find(isVisibleAndEnabled);
        const initialUserCount = document.querySelectorAll(userSelector).length;

        window.__submit_status = 'pending';
        (async () => {
            let submitClicked = false;
            try {
                if (!composer || !expectedText) {
                    window.__submit_status = 'safe: ChatGPT composer or prompt was empty';
                    return;
                }
                if (!normalize(readText(composer)).includes(expectedText)) {
                    window.__submit_status = 'safe: prompt text was not present in the ChatGPT composer';
                    return;
                }

                let button = null;
                for (let attempt = 0; attempt < 150; attempt += 1) {
                    button = sendSelectors
                        .map((selector) => document.querySelector(selector))
                        .find((element) => isVisibleAndEnabled(element) && !isStopButton(element));
                    if (button) break;
                    await new Promise((resolve) => setTimeout(resolve, 100));
                }
                if (!button) {
                    window.__submit_status = 'safe: ChatGPT send button did not become active';
                    return;
                }
                const providerFailureAtStart = providerFailureVisible();
                button.click();
                submitClicked = true;

                for (let attempt = 0; attempt < 900; attempt += 1) {
                    if (submitClicked && !providerFailureAtStart && providerFailureVisible()) {
                        window.__submit_status = 'provider_rejected: ChatGPT rejected the submitted prompt before creating a response turn';
                        return;
                    }
                    const messages = Array.from(document.querySelectorAll(userSelector));
                    if (messages.length > initialUserCount + 1) {
                        window.__submit_status = 'unknown: unexpected ChatGPT user message count after submit';
                        return;
                    }
                    const latestMessage = messages[messages.length - 1];
                    const latestText = normalize(latestMessage ? readText(latestMessage) : '');
                    const echo = verifyPromptEcho(prompt, latestText);
                    if (messages.length === initialUserCount + 1 && echo.verified) {
                        window.__submit_status = 'success:' + JSON.stringify({
                            clicked: true,
                            user_message_verified: true,
                            verification: 'semantic_projection_v2',
                            anchor_matches: echo.anchor_matches,
                            anchor_required: echo.anchor_required
                        });
                        return;
                    }
                    // ChatGPT collapses long user prompts in the transcript
                    // (head + tail + a localized "show more" control). The
                    // rendered projection is therefore not a complete echo of
                    // the submitted prompt. Once the conversation backend is
                    // available, verify the full persisted user message there;
                    // only the post-click backend record may turn this into a
                    // success, so pre-click failures remain safe.
                    if (attempt >= 10 && attempt % 50 === 0) {
                        const backend = await verifyBackendPromptEcho();
                        if (backend && backend.verified === true) {
                            window.__submit_status = 'success:' + JSON.stringify({
                                clicked: true,
                                user_message_verified: true,
                                verification: 'backend_conversation_v1',
                                backend_user_message_id: backend.message_id,
                                dom_echo: echo,
                                backend_status: backend.status
                            });
                            return;
                        }
                    }
                    await new Promise((resolve) => setTimeout(resolve, 100));
                }
                window.__submit_status = 'unknown: ChatGPT did not render the submitted prompt in the conversation';
            } catch (error) {
                window.__submit_status = (submitClicked ? 'unknown: ' : 'safe: ') +
                    'ChatGPT submission verification failed';
            }
        })();
        return true;
    }"#
    .replace("__PROMPT__", &prompt_json)
    .replace("__PROMPT_ECHO_VERIFIER__", echo_verifier.trim())
    .replace("__USER_SELECTOR__", &user_selector_json)
    .replace("__SEND_SELECTORS__", send_selectors_json)
    .replace(
        "__STOP_SELECTORS__",
        Provider::ChatGpt.stop_button_selectors_json(),
    )
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    ))
}

fn insert_chatgpt_prompt_text(
    config_path: &str,
    prompt: &str,
    verbose: bool,
) -> Result<(), String> {
    let token = Uuid::new_v4().to_string();
    let token_json = serde_json::to_string(&token)
        .map_err(|_| "Failed to serialize prompt token".to_string())?;
    let marker_js = format!(
        "() => {{ window.__ask_bridge_prompt_input_token = {}; return true; }}",
        token_json
    );
    let marked = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": marker_js }),
    )?;
    if !parse_script_result(&marked)?.as_bool().unwrap_or(false) {
        return Err("Failed to mark the owned ChatGPT page for prompt input".to_string());
    }

    let mut command = Command::new("node");
    command
        .arg("-e")
        .arg(include_str!("chatgpt_prompt_input.js"))
        .arg(&token);
    if owned_page_binding().is_some() {
        // The isolated new-tab path always owns a fresh ChatGPT tab. ChatGPT
        // restores the account's last unsent draft into that tab, so replace
        // it atomically before inserting this request. Never replace drafts
        // on an unowned, user-existing tab.
        command.arg("--replace-existing");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "ChatGPT native prompt input helper unavailable".to_string())?;
    let write_result = child
        .stdin
        .take()
        .ok_or_else(|| "ChatGPT prompt input pipe unavailable".to_string())?
        .write_all(prompt.as_bytes());
    if let Err(error) = write_result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("ChatGPT prompt input could not be sent: {}", error));
    }
    let output = child
        .wait_with_output()
        .map_err(|_| "ChatGPT native prompt input did not finish".to_string())?;
    if !output.status.success() || output.stdout.as_slice() != b"prompt-inserted\n" {
        if verbose {
            let diagnostic = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !diagnostic.is_empty() {
                eprintln!("ChatGPT prompt input diagnostic: {}", diagnostic);
            }
        }
        return Err("ChatGPT native prompt input failed".to_string());
    }
    Ok(())
}

fn submit_chatgpt_regular_prompt(
    config_path: &str,
    prompt: &str,
    verbose: bool,
) -> Result<String, PromptSubmissionFailure> {
    insert_chatgpt_prompt_text(config_path, prompt, verbose)
        .map_err(PromptSubmissionFailure::safe)?;
    let submit_js =
        build_chatgpt_prompt_submission_script(prompt).map_err(PromptSubmissionFailure::safe)?;
    let started = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": submit_js }),
    )
    .map_err(PromptSubmissionFailure::unknown)?;
    if !parse_script_result(&started)
        .map_err(PromptSubmissionFailure::unknown)?
        .as_bool()
        .unwrap_or(false)
    {
        return Err(PromptSubmissionFailure::unknown(
            "Failed to start verified ChatGPT prompt submission",
        ));
    }

    wait_for_chatgpt_submit_status(config_path)
}

fn insert_gemini_prompt_text(config_path: &str, prompt: &str, verbose: bool) -> Result<(), String> {
    let token = Uuid::new_v4().to_string();
    let token_json = serde_json::to_string(&token)
        .map_err(|_| "Failed to serialize Gemini prompt token".to_string())?;
    let marker_js = format!(
        "() => {{ window.__ask_bridge_gemini_prompt_token = {}; return true; }}",
        token_json
    );
    let marked = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": marker_js }),
    )?;
    if !parse_script_result(&marked)?.as_bool().unwrap_or(false) {
        return Err("Failed to mark the owned Gemini page for prompt input".to_string());
    }

    let mut child = Command::new("node")
        .arg("-e")
        .arg(include_str!("gemini_prompt_submission.js"))
        .arg(&token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Gemini native prompt input helper unavailable".to_string())?;
    let write_result = child
        .stdin
        .take()
        .ok_or_else(|| "Gemini prompt input pipe unavailable".to_string())?
        .write_all(prompt.as_bytes());
    if let Err(error) = write_result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("Gemini prompt input could not be sent: {}", error));
    }
    let output = child
        .wait_with_output()
        .map_err(|_| "Gemini native prompt input did not finish".to_string())?;
    if !output.status.success() || output.stdout.as_slice() != b"prompt-inserted\n" {
        if verbose {
            let diagnostic = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !diagnostic.is_empty() {
                eprintln!("Gemini prompt input diagnostic: {}", diagnostic);
            }
        }
        return Err("Gemini native prompt input failed".to_string());
    }
    Ok(())
}

fn build_gemini_prompt_submission_script(
    prompt: &str,
    baseline: &AttachmentBaseline,
    expected_document_names: &[String],
    expected_image_count: usize,
    require_image_tool: bool,
) -> Result<String, String> {
    let prompt_json =
        serde_json::to_string(prompt).map_err(|_| "Failed to serialize prompt text".to_string())?;
    let user_selector_json = serde_json::to_string(Provider::Gemini.user_selector())
        .map_err(|_| "Failed to serialize Gemini user message selector".to_string())?;
    let expected_docs_json = serde_json::to_string(expected_document_names)
        .map_err(|_| "Failed to serialize expected attachment names".to_string())?;
    let baseline_doc_counts_json = serde_json::to_string(&baseline.document_counts)
        .map_err(|_| "Failed to serialize baseline doc counts".to_string())?;
    let baseline_image_srcs_json = serde_json::to_string(&baseline.image_srcs)
        .map_err(|_| "Failed to serialize baseline image srcs".to_string())?;
    let send_selectors_json = Provider::Gemini.send_button_selectors_json();
    let echo_verifier = include_str!("chatgpt_prompt_echo_verifier.js");

    Ok(r#"() => {
        const prompt = __PROMPT__;
        const userSelector = __USER_SELECTOR__;
        const sendSelectors = __SEND_SELECTORS__;
        const composerSelectors = __COMPOSER_SELECTORS__;
        const stopSelectors = __STOP_SELECTORS__;
        const expectedDocs = __EXPECTED_DOCS__;
        const baselineDocCounts = __BASELINE_DOC_COUNTS__;
        const baselineUnmatchedDocCount = __BASELINE_UNMATCHED_DOC_COUNT__;
        const baselineImageSrcs = __BASELINE_IMAGE_SRCS__;
        const expectedImageCount = __EXPECTED_IMAGE_COUNT__;
        const requireImageTool = __REQUIRE_IMAGE_TOOL__;
        const verifyPromptEcho = __PROMPT_ECHO_VERIFIER__;
        const normalize = (value) => String(value || '')
            .normalize('NFC')
            .replace(/[\u200B-\u200D\uFEFF]/g, '')
            .replace(/\s+/gu, ' ')
            .trim();
        const readText = (element) => typeof element.value === 'string'
            ? element.value
            : (element.innerText || element.textContent || '');
        const isVisible = (element) => {
            if (!element) return false;
            const style = window.getComputedStyle(element);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
            const rect = element.getBoundingClientRect();
            return rect.width > 0 && rect.height > 0;
        };
        const isVisibleAndEnabled = (element) => {
            if (!isVisible(element) || element.disabled || element.getAttribute('aria-disabled') === 'true') return false;
            return true;
        };
        const isStopButton = (element) => stopSelectors.some((selector) => {
            try { return element.matches(selector); } catch (_) { return false; }
        });
        const module = undefined;
__GEMINI_ATTACHMENT_PROJECTION_JS__
__GEMINI_IMAGE_MODE_JS__
        const resolveOwnedComposer = () => {
            const owned = resolveGeminiComposerRoot(document, composerSelectors, isVisibleAndEnabled);
            return owned;
        };
        const verifyLiveAttachmentsBeforeClick = (root) => geminiPreClickVerify(
            root,
            expectedDocs,
            expectedImageCount,
            {
                document_counts: baselineDocCounts,
                unmatched_doc_count: baselineUnmatchedDocCount,
                image_srcs: baselineImageSrcs,
            },
            isVisible,
        );
        const providerFailurePattern = /(?:你提交的訊息太長|訊息太長|消息過長|message\s+(?:is\s+)?too\s+long|prompt\s+(?:is\s+)?too\s+long|content policy|內容政策|too many requests|太多要求|temporarily limited|暫時限制|something went wrong|發生錯誤)/i;
        const providerFailureVisible = () => Array.from(document.querySelectorAll('[role="alert"]'))
            .filter(isVisibleAndEnabled)
            .some((element) => providerFailurePattern.test(String(element.innerText || element.textContent || '')));
        const expectedText = normalize(prompt);
        const initialUserCount = document.querySelectorAll(userSelector).length;

        window.__submit_status = 'pending';
        (async () => {
            let submitClicked = false;
            try {
                if (window.location.origin !== 'https://gemini.google.com') {
                    window.__submit_status = 'safe: Gemini page origin mismatch before click';
                    return;
                }
                if (!expectedText) {
                    window.__submit_status = 'safe: Gemini prompt was empty';
                    return;
                }
                const initialOwned = resolveOwnedComposer();
                if (!initialOwned || normalize(readText(initialOwned.composer)) !== expectedText) {
                    window.__submit_status = 'safe: Gemini composer or prompt text mismatch before click';
                    return;
                }

                let button = null;
                let ownedNow = null;
                for (let attempt = 0; attempt < 150; attempt += 1) {
                    ownedNow = resolveOwnedComposer();
                    if (ownedNow) {
                        button = sendSelectors
                            .map((selector) => ownedNow.root.querySelector(selector))
                            .find((element) => isVisibleAndEnabled(element) && !isStopButton(element) && ownedNow.root.contains(element));
                        if (button) break;
                    }
                    await new Promise((resolve) => setTimeout(resolve, 100));
                }
                if (!button || !ownedNow) {
                    window.__submit_status = 'safe: Gemini send button did not become active in composer';
                    return;
                }
                // Synchronous pre-click verification barrier: re-check origin, owned composer,
                // normalized prompt, attachments, and in-composer send button immediately before click.
                if (window.location.origin !== 'https://gemini.google.com') {
                    window.__submit_status = 'safe: Gemini origin changed right before click';
                    return;
                }
                const preClickOwned = resolveOwnedComposer();
                if (!preClickOwned || !preClickOwned.root.contains(button) || !isVisibleAndEnabled(button) || isStopButton(button)) {
                    window.__submit_status = 'safe: Gemini send button ownership lost before click';
                    return;
                }
                if (normalize(readText(preClickOwned.composer)) !== expectedText) {
                    window.__submit_status = 'safe: Gemini prompt drifted right before click';
                    return;
                }
                const attCheck = verifyLiveAttachmentsBeforeClick(preClickOwned.root);
                if (!attCheck.ok) {
                    window.__submit_status = 'safe: Gemini attachment pre-click verification failed (' + attCheck.reason + ')';
                    return;
                }
                if (requireImageTool) {
                    const imageToolCheck = verifyImageToolSelected(preClickOwned.root);
                    if (!imageToolCheck.ok) {
                        window.__submit_status = 'safe: Gemini image tool pre-click verification failed (' + imageToolCheck.reason + ')';
                        return;
                    }
                }

                const providerFailureAtStart = providerFailureVisible();
                button.click();
                submitClicked = true;

                for (let attempt = 0; attempt < 900; attempt += 1) {
                    if (submitClicked && !providerFailureAtStart && providerFailureVisible()) {
                        window.__submit_status = 'provider_rejected: Gemini rejected the submitted prompt';
                        return;
                    }
                    const messages = Array.from(document.querySelectorAll(userSelector));
                    if (messages.length > initialUserCount + 1) {
                        window.__submit_status = 'unknown: unexpected Gemini user message count after submit';
                        return;
                    }
                    if (messages.length === initialUserCount + 1) {
                        const latestMessage = messages[messages.length - 1];
                        const latestText = normalize(latestMessage ? readText(latestMessage) : '');
                        const echo = verifyPromptEcho(prompt, latestText);
                        if (echo.verified) {
                            window.__submit_status = 'success:' + JSON.stringify({
                                clicked: true,
                                user_message_verified: true,
                                verification: 'semantic_projection_v2',
                                anchor_matches: echo.anchor_matches,
                                anchor_required: echo.anchor_required
                            });
                            return;
                        }
                    }
                    await new Promise((resolve) => setTimeout(resolve, 100));
                }
                window.__submit_status = 'unknown: Gemini did not render the submitted prompt in the conversation';
            } catch (_) {
                window.__submit_status = (submitClicked ? 'unknown: ' : 'safe: ') +
                    'Gemini submission verification failed';
            }
        })();
        return true;
    }"#
    .replace("__PROMPT__", &prompt_json)
    .replace("__PROMPT_ECHO_VERIFIER__", echo_verifier.trim())
    .replace("__USER_SELECTOR__", &user_selector_json)
    .replace("__SEND_SELECTORS__", send_selectors_json)
    .replace("__EXPECTED_DOCS__", &expected_docs_json)
    .replace("__BASELINE_DOC_COUNTS__", &baseline_doc_counts_json)
    .replace(
        "__BASELINE_UNMATCHED_DOC_COUNT__",
        &baseline.unmatched_doc_count.to_string(),
    )
    .replace("__BASELINE_IMAGE_SRCS__", &baseline_image_srcs_json)
    .replace("__EXPECTED_IMAGE_COUNT__", &expected_image_count.to_string())
    .replace("__REQUIRE_IMAGE_TOOL__", if require_image_tool { "true" } else { "false" })
    .replace(
        "__STOP_SELECTORS__",
        Provider::Gemini.stop_button_selectors_json(),
    )
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::Gemini.composer_selectors_json(),
    )
    .replace(
        "__GEMINI_ATTACHMENT_PROJECTION_JS__",
        include_str!("gemini_attachment_projection.js"),
    )
    .replace("__GEMINI_IMAGE_MODE_JS__", include_str!("gemini_image_mode.js")))
}

fn submit_gemini_regular_prompt(
    config_path: &str,
    prompt: &str,
    baseline: &AttachmentBaseline,
    expected_document_names: &[String],
    expected_image_count: usize,
    require_image_tool: bool,
    verbose: bool,
) -> Result<String, PromptSubmissionFailure> {
    insert_gemini_prompt_text(config_path, prompt, verbose)
        .map_err(PromptSubmissionFailure::safe)?;
    let submit_js = build_gemini_prompt_submission_script(
        prompt,
        baseline,
        expected_document_names,
        expected_image_count,
        require_image_tool,
    )
    .map_err(PromptSubmissionFailure::safe)?;
    let started = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": submit_js }),
    )
    .map_err(PromptSubmissionFailure::unknown)?;
    if !parse_script_result(&started)
        .map_err(PromptSubmissionFailure::unknown)?
        .as_bool()
        .unwrap_or(false)
    {
        return Err(PromptSubmissionFailure::unknown(
            "Failed to start verified Gemini prompt submission",
        ));
    }

    wait_for_chatgpt_submit_status(config_path)
}

fn submit_prompt_to_provider(
    config_path: &str,
    provider: Provider,
    prompt: &str,
    attachment_baseline: Option<&AttachmentBaseline>,
    expected_document_names: &[String],
    expected_image_count: usize,
    require_image_tool: bool,
    verbose: bool,
) -> Result<String, PromptSubmissionFailure> {
    if provider == Provider::ChatGpt
        && let Some(parts) = parse_chatgpt_agent_prompt(prompt)
    {
        // Agent-mention mode predates the click-aware verifier.  Until it is
        // migrated to the same page-side contract, any failure after durable
        // intent stays conservatively unknown.
        return submit_chatgpt_agent_prompt(config_path, &parts, verbose)
            .map_err(PromptSubmissionFailure::unknown);
    }
    if provider == Provider::ChatGpt {
        return submit_chatgpt_regular_prompt(config_path, prompt, verbose);
    }
    if provider == Provider::Gemini {
        let default_baseline = AttachmentBaseline::default();
        return submit_gemini_regular_prompt(
            config_path,
            prompt,
            attachment_baseline.unwrap_or(&default_baseline),
            expected_document_names,
            expected_image_count,
            require_image_tool,
            verbose,
        );
    }

    submit_regular_prompt(config_path, provider, prompt, verbose)
        .map_err(PromptSubmissionFailure::unknown)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResponseBaseline {
    initial_user_count: usize,
    initial_assistant_count: usize,
    ownership_token: String,
}

fn establish_response_baseline(
    config_path: &str,
    provider: Provider,
) -> Result<ResponseBaseline, String> {
    let ownership_token = Uuid::new_v4().to_string();
    let token_json = serde_json::to_string(&ownership_token)
        .map_err(|_| "Failed to serialize response ownership token".to_string())?;
    let assistant_selector = serde_json::to_string(provider.assistant_selector())
        .map_err(|_| "Failed to serialize assistant selector".to_string())?;
    let user_selector = serde_json::to_string(provider.user_selector())
        .map_err(|_| "Failed to serialize user selector".to_string())?;
    let home_url_json = serde_json::to_string(provider.home_url())
        .map_err(|_| "Failed to serialize provider URL".to_string())?;
    let script = r#"() => {
            const stopSelectors = __STOP_SELECTORS__;
            const isVisibleControl = (element) => {
                if (!element) return false;
                const style = window.getComputedStyle(element);
                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = element.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            };
            window.__ask_bridge_response_owner_v1 = __TOKEN__;
__CANONICAL_TURN_GROUP_JS__
            return {
                ownership_token_set: window.__ask_bridge_response_owner_v1 === __TOKEN__,
                provider_url_owned: window.location.origin === new URL(__PROVIDER_HOME_URL__).origin,
                generation_control_visible: Boolean(stopSelectors
                    .map((selector) => document.querySelector(selector))
                    .find(isVisibleControl)),
                user_count: turnGroups(__USER_SELECTOR__).length,
                assistant_count: turnGroups(__ASSISTANT_SELECTOR__).length
            };
        }"#
    .replace("__STOP_SELECTORS__", provider.stop_button_selectors_json())
    .replace("__TOKEN__", &token_json)
    .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
    .replace("__USER_SELECTOR__", &user_selector)
    .replace("__CANONICAL_TURN_GROUP_JS__", CANONICAL_TURN_GROUP_JS)
    .replace("__PROVIDER_HOME_URL__", &home_url_json);
    let result = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({"function": script}),
    )?;
    let value = parse_script_result(&result)?;
    if !value["ownership_token_set"].as_bool().unwrap_or(false) {
        return Err("Failed to establish response page ownership".to_string());
    }
    if !value["provider_url_owned"].as_bool().unwrap_or(false) {
        return Err("Provider page changed before prompt submission".to_string());
    }
    if value["generation_control_visible"]
        .as_bool()
        .unwrap_or(true)
    {
        return Err("Provider was already generating before prompt submission".to_string());
    }
    let initial_user_count = value["user_count"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| "Response baseline returned an invalid user count".to_string())?;
    let initial_assistant_count = value["assistant_count"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| "Response baseline returned an invalid assistant count".to_string())?;
    Ok(ResponseBaseline {
        initial_user_count,
        initial_assistant_count,
        ownership_token,
    })
}

fn build_response_probe_script(
    provider: Provider,
    baseline: &ResponseBaseline,
) -> Result<String, String> {
    let token_json = serde_json::to_string(&baseline.ownership_token)
        .map_err(|_| "Failed to serialize response ownership token".to_string())?;
    let home_url_json = serde_json::to_string(provider.home_url())
        .map_err(|_| "Failed to serialize provider URL".to_string())?;
    let assistant_selector = serde_json::to_string(provider.assistant_selector())
        .map_err(|_| "Failed to serialize assistant selector".to_string())?;
    let user_selector = serde_json::to_string(provider.user_selector())
        .map_err(|_| "Failed to serialize user selector".to_string())?;
    let is_gemini = if provider == Provider::Gemini {
        "true"
    } else {
        "false"
    };
    Ok(r#"() => {
            const stopSelectors = __STOP_SELECTORS__;
            const assistantSelector = __ASSISTANT_SELECTOR__;
            const userSelector = __USER_SELECTOR__;
            const minimumImageDimension = __MINIMUM_IMAGE_DIMENSION__;
            const isGemini = __IS_GEMINI__;
            const isVisibleControl = (el) => {
                if (!el) return false;
                const style = window.getComputedStyle(el);
                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            };
            const isLargeLoadedImage = (img) => {
                const src = img.currentSrc || img.src || '';
                if (!img.complete || img.naturalWidth < minimumImageDimension || img.naturalHeight < minimumImageDimension) return false;
                if (src.includes('avatar') || src.includes('profile')) return false;
                return src.startsWith('http') || src.startsWith('blob:') || src.startsWith('data:image/');
            };
            const domSignature = (elements) => {
                let length = 0;
                let hash = 2166136261;
                for (const element of elements || []) {
                    const source = element ? (element.innerHTML || '') : '';
                    length += source.length;
                    for (let index = 0; index < source.length; index += 1) {
                        hash ^= source.charCodeAt(index);
                        hash = Math.imul(hash, 16777619);
                    }
                }
                return `${length}:${(hash >>> 0).toString(16)}`;
            };
            const textSignature = (value) => {
                const text = String(value || '');
                let hash = 2166136261;
                for (let index = 0; index < text.length; index += 1) {
                    hash ^= text.charCodeAt(index);
                    hash = Math.imul(hash, 16777619);
                }
                return `${text.length}:${(hash >>> 0).toString(16)}`;
            };
__CANONICAL_TURN_GROUP_JS__
__TURN_IDENTITY_JS__
            const module = undefined;
__GEMINI_TURN_PROJECTION_JS__
            const conversationId = isGemini
                ? geminiConversationId(window.location)
                : (() => {
                    const match = window.location.pathname.match(/^\/(?:c|app)\/([^/?#]+)/);
                    return match ? `conversation:${match[1]}` : `home:${window.location.origin}`;
                })();
            const assistantGroups = isGemini
                ? geminiTurnGroups(document, GEMINI_ASSISTANT_SELECTOR)
                : turnGroups(assistantSelector);
            const userGroups = isGemini
                ? geminiTurnGroups(document, GEMINI_USER_SELECTOR)
                : turnGroups(userSelector);
            const latestGroup = assistantGroups[assistantGroups.length - 1] || null;
            const contentNodes = latestGroup ? latestGroup.nodes : [];
            const latest = contentNodes[contentNodes.length - 1] || null;
            const identity = isGemini ? geminiTurnIdentity(latestGroup) : turnIdentity(latestGroup);
            const turnId = identity.turnId;
            const artifactIds = identity.artifactIds;
            const loadedImages = [];
            let geminiImageCandidates = [];
            if (isGemini) {
                geminiImageCandidates = findGeminiFinalGeneratedImages(latestGroup, minimumImageDimension);
                for (const img of geminiImageCandidates) {
                    loadedImages.push(img);
                }
            } else {
                const seenImageSources = new Set();
                for (const node of contentNodes) {
                    for (const img of Array.from(node.querySelectorAll('img')).filter(isLargeLoadedImage)) {
                        const src = img.currentSrc || img.src || '';
                        if (seenImageSources.has(src)) continue;
                        seenImageSources.add(src);
                        loadedImages.push(img);
                    }
                }
            }
            const generationControl = stopSelectors
                .map((selector) => document.querySelector(selector))
                .find(isVisibleControl);
            // ChatGPT marks a streaming turn as in_progress until the final
            // answer is complete. The stop button can disappear before the last
            // tokens render, so the turn state is part of the same signal.
            const turnStates = isGemini ? [] : document.querySelectorAll('[data-talvt-turn-state]');
            const latestTurnRoot = turnStates.length > 0
                ? turnStates[turnStates.length - 1]
                : null;
            const latestTurnState = latestTurnRoot
                ? latestTurnRoot.getAttribute('data-talvt-turn-state')
                : '';
            const generationControlVisible = isGemini
                ? isGeminiGenerating(document, latestGroup, stopSelectors, isVisibleControl)
                : (Boolean(generationControl) || latestTurnState === 'in_progress');
            const latestText = contentNodes.map((node) => node.textContent || '').join('\n');
            const providerFailurePattern = /(?:你提交的訊息太長|訊息太長|消息過長|message\s+(?:is\s+)?too\s+long|prompt\s+(?:is\s+)?too\s+long|content policy|內容政策|too many requests|太多要求|temporarily limited|暫時限制)/i;
            const geminiRefusalPattern = /(?:身为一个语言模型|身為一個語言模型|作为一个语言模型|作為一個語言模型|(?:没|沒)办法提供这方面的(?:帮|幫)助|(?:沒|没)辦法提供這方面的(?:幫助|協助)|無法提供這方面的(?:協助|幫助)|(?:無法|不能|无法)(?:為你|为您|幫你|帮你)?(?:生成|建立|製作|制作|繪製|绘制)(?:這張|这张|此|該|该)?(?:圖|图)(?:片|像)|i(?:'m| am) (?:just )?a language model|as (?:an? )?(?:ai )?language model|i (?:can't|cannot) help with that|i (?:can't|cannot|am unable to) (?:generate|create) (?:that |this |an? )?image)/i;
            const chatGptTurnFailurePattern = /(?:圖像生成失敗|圖片生成失敗|图像生成失败|图片生成失败|image generation failed|failed to generate (?:an? )?image|error (?:creating|generating) (?:the )?image|unable to generate (?:that |this |an? )?image|couldn't generate (?:that |this |an? )?image|something went wrong|發生錯誤|发生错误|出了點問題|出了点问题)/i;
            const chatGptRefusalPattern = /(?:無法(?:為你|幫你)?(?:生成|建立|製作|繪製).*圖|違反.*內容政策|圖像生成失敗|圖片生成失敗|图像生成失败|图片生成失败|image generation failed|failed to generate (?:an? )?image|error (?:creating|generating) (?:the )?image|unable to generate (?:that |this |an? )?image|couldn't generate (?:that |this |an? )?image|something went wrong|發生錯誤|发生错误|出了點問題|出了点问题|i (?:'m|am) (?:unable|not able) to (?:generate|create)|i (?:can't|cannot) (?:generate|create) (?:that |this |an? )?image|violates? our content polic|doesn't follow our content polic)/i;
            const generationTransitionPattern = /(?:正在建立圖|正在生成圖|creating image|generating image|getting started)/i;
            const turnUserBoundary = '[data-chatgpt-search-unit-key$=":user"], [data-message-author-role="user"], [data-conversation-role="user"]';
            const turnAssistantBoundary = '[data-chatgpt-search-unit-key$=":assistant"], [data-message-author-role="assistant"], [data-conversation-role="assistant"], [data-testid="generated-image-gallery"]';
            const visibleProviderAlerts = Array.from(document.querySelectorAll('[role="alert"]'))
                .filter(isVisibleControl)
                .map((element) => String(element.innerText || element.textContent || '').trim())
                .filter((text, index, values) => Boolean(text) && values.indexOf(text) === index);
            const latestProviderFailure = providerFailurePattern.test(latestText) ? latestText : '';
            const normalizedLatestBody = latestText
                .trim()
                .replace(/^(?:Gemini\s*(?:說了|说了|said)\s*)+/i, '')
                .trim();
            const latestGeminiRefusal = isGemini
                && loadedImages.length === 0
                && !generationControlVisible
                && normalizedLatestBody.length > 0
                && normalizedLatestBody.length <= 400
                && !normalizedLatestBody.startsWith('{')
                && geminiRefusalPattern.test(normalizedLatestBody)
                ? normalizedLatestBody
                : '';
            const latestChatGptRefusal = !isGemini
                && loadedImages.length === 0
                && !generationControlVisible
                && normalizedLatestBody.length > 0
                && normalizedLatestBody.length <= 400
                && !normalizedLatestBody.startsWith('{')
                && !generationTransitionPattern.test(normalizedLatestBody)
                && chatGptRefusalPattern.test(normalizedLatestBody)
                ? normalizedLatestBody
                : '';
            const latestChatGptTurnFailure = !isGemini
                && latestTurnRoot
                && latestTurnState === 'complete'
                && loadedImages.length === 0
                && !generationControlVisible
                ? Array.from(latestTurnRoot.children || [])
                    .filter(isVisibleControl)
                    .filter((child) => !(child.matches?.(turnUserBoundary)
                        || child.querySelector?.(turnUserBoundary)
                        || child.matches?.(turnAssistantBoundary)
                        || child.querySelector?.(turnAssistantBoundary)))
                    .map((child) => String(child.innerText || child.textContent || '').trim())
                    .find((text) => text.length > 0
                        && text.length <= 400
                        && !text.startsWith('{')
                        && !generationTransitionPattern.test(text)
                        && chatGptTurnFailurePattern.test(text)) || ''
                : '';
            const providerFailureText = visibleProviderAlerts
                .filter((text) => providerFailurePattern.test(text))
                .join('\n') || latestProviderFailure || latestGeminiRefusal || latestChatGptRefusal || latestChatGptTurnFailure;
            const providerFailureVisible = Boolean(providerFailureText.trim());
            let providerUrlOwned = false;
            try {
                providerUrlOwned = window.location.origin === new URL(__PROVIDER_HOME_URL__).origin;
            } catch (_) {
                providerUrlOwned = false;
            }
            return {
                ownership_token_matches: window.__ask_bridge_response_owner_v1 === __TOKEN__,
                provider_url_owned: providerUrlOwned,
                url: window.location.href,
                conversation_id: conversationId,
                turn_id: turnId,
                artifact_ids: artifactIds,
                user_count: userGroups.length,
                assistant_count: assistantGroups.length,
                generation_control_visible: generationControlVisible,
                content_present: Boolean((latestText || '').trim().length > 0 || loadedImages.length > 0),
                content_text_length: (latestText || '').trim().length,
                provider_failure_visible: providerFailureVisible,
                provider_failure_signature: providerFailureVisible
                    ? textSignature(providerFailureText.trim())
                    : '',
                loaded_large_image_count: loadedImages.length,
                image_candidates: isGemini ? geminiImageCandidates : [],
                dom_signature: domSignature(contentNodes)
            };
        }"#
    .replace("__STOP_SELECTORS__", provider.stop_button_selectors_json())
    .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
    .replace("__USER_SELECTOR__", &user_selector)
    .replace("__IS_GEMINI__", is_gemini)
    .replace("__CANONICAL_TURN_GROUP_JS__", CANONICAL_TURN_GROUP_JS)
    .replace("__TURN_IDENTITY_JS__", TURN_IDENTITY_JS)
    .replace("__GEMINI_TURN_PROJECTION_JS__", include_str!("gemini_turn_projection.js"))
    .replace(
        "__MINIMUM_IMAGE_DIMENSION__",
        &GENERATED_IMAGE_MIN_DIMENSION.to_string(),
    )
    .replace("__PROVIDER_HOME_URL__", &home_url_json)
    .replace("__TOKEN__", &token_json))
}

/// Build an awaited JS probe that reads the newest assistant message of the
/// current conversation through ChatGPT's own backend API.
///
/// The tool response is the response text itself; it never depends on
/// client-side rendering, the clipboard or window focus.  The access token
/// is read once from the same-origin session endpoint and cached in the
/// page; a 401/403 clears the cache so the next poll re-fetches it.
fn build_backend_response_probe_script(provider: Provider) -> Result<String, String> {
    if provider != Provider::ChatGpt {
        return Err("backend response probe is only implemented for ChatGPT".to_string());
    }
    Ok(format!(
        r#"async () => {{
            const result = {{
                ok: false,
                reason: '',
                conversation_id: '',
                user_count: 0,
                answer_count: 0,
                answers_after_last_user: 0,
                has_image_after_last_user: false,
                has_in_progress_after_last_user: false,
                last_assistant_id: '',
                last_assistant_status: '',
                last_assistant_text: ''
            }};
            try {{
                const match = (window.location.pathname || '').match(/^\/c\/([^/?#]+)/);
                if (!match) {{
                    result.reason = 'no_conversation';
                    return result;
                }}
                const conversationId = match[1];
                result.conversation_id = conversationId;
                let token = window.__ask_bridge_backend_token_v1 || '';
                if (!token) {{
                    const sessionResponse = await fetch('/api/auth/session', {{ credentials: 'include' }});
                    if (!sessionResponse.ok) {{
                        result.reason = 'session_http_' + sessionResponse.status;
                        return result;
                    }}
                    const session = await sessionResponse.json();
                    token = (session && session.accessToken) || '';
                    if (!token) {{
                        result.reason = 'no_access_token';
                        return result;
                    }}
                    window.__ask_bridge_backend_token_v1 = token;
                }}
                const controller = new AbortController();
                const timer = setTimeout(() => controller.abort(), {fetch_timeout_ms});
                let response;
                try {{
                    response = await fetch('/backend-api/conversation/' + conversationId, {{
                        credentials: 'include',
                        headers: {{ Authorization: 'Bearer ' + token }},
                        signal: controller.signal
                    }});
                }} finally {{
                    clearTimeout(timer);
                }}
                if (response.status === 401 || response.status === 403) {{
                    window.__ask_bridge_backend_token_v1 = '';
                }}
                if (!response.ok) {{
                    result.reason = 'conversation_http_' + response.status;
                    return result;
                }}
                const data = await response.json();
                const mapping = (data && data.mapping) || {{}};
                const chainNodes = [];
                const seen = new Set();
                let nodeId = data && data.current_node;
                while (nodeId && mapping[nodeId] && !seen.has(nodeId)) {{
                    seen.add(nodeId);
                    chainNodes.push({{ id: nodeId, node: mapping[nodeId] }});
                    nodeId = mapping[nodeId].parent;
                }}
                const chainEntries = chainNodes
                    .filter((entry) => entry.node && entry.node.message)
                    .map((entry) => ({{ id: entry.id, message: entry.node.message }}));
                chainEntries.sort((left, right) => (left.message.create_time || 0) - (right.message.create_time || 0));
                const messages = chainEntries.map((entry) => entry.message);
                const isUserPrompt = (message) => Boolean(
                    message.author
                    && message.author.role === 'user'
                    && !message.author.name
                );
                // ChatGPT expands one logical turn into several assistant-role
                // nodes (code, thoughts, reasoning_recap, then the final text).
                // Only the provider's turn boundary marker `end_turn === true`
                // identifies the message that actually answers the prompt.
                const isAnswer = (message) => Boolean(
                    message.author
                    && message.author.role === 'assistant'
                    && message.end_turn === true
                );
                let lastUserIndex = -1;
                let lastUserNodeId = '';
                chainEntries.forEach((entry, index) => {{
                    if (isUserPrompt(entry.message)) {{
                        lastUserIndex = index;
                        lastUserNodeId = entry.id;
                    }}
                }});
                if (lastUserNodeId) {{
                    const isStrictDescendant = (candidateId, ancestorId) => {{
                        const visited = new Set();
                        let parentId = mapping[candidateId] && mapping[candidateId].parent;
                        while (parentId && !visited.has(parentId)) {{
                            if (parentId === ancestorId) return true;
                            visited.add(parentId);
                            parentId = mapping[parentId] && mapping[parentId].parent;
                        }}
                        return false;
                    }};
                    for (const [candidateId, node] of Object.entries(mapping)) {{
                        if (!node || !node.message || candidateId === lastUserNodeId
                            || !isStrictDescendant(candidateId, lastUserNodeId)) continue;
                        const message = node.message;
                        const role = message.author && message.author.role;
                        if (role === 'user') continue;
                        if (String(message.status || '') === 'in_progress') {{
                            result.has_in_progress_after_last_user = true;
                        }}
                        const content = message.content || {{}};
                        const metadata = message.metadata || {{}};
                        const contentType = String(content.content_type || '').toLowerCase();
                        const parts = Array.isArray(content.parts) ? content.parts : [];
                        const hasImagePart = parts.some((part) => Boolean(
                            part
                            && typeof part === 'object'
                            && (part.asset_pointer
                                || part.image_url
                                || String(part.content_type || '').toLowerCase().includes('image'))
                        ));
                        const attachments = Array.isArray(metadata.attachments)
                            ? metadata.attachments
                            : [];
                        const hasImageAttachment = attachments.some((attachment) => Boolean(
                            attachment
                            && String(attachment.mime_type || '').toLowerCase().startsWith('image/')
                        ));
                        if (contentType === 'multimodal_text'
                            || contentType.includes('image')
                            || hasImagePart
                            || Boolean(metadata.dalle)
                            || hasImageAttachment) {{
                            result.has_image_after_last_user = true;
                        }}
                    }}
                }}
                const answersAfterLastUser = messages.filter(
                    (message, index) => index > lastUserIndex && isAnswer(message)
                );
                result.user_count = messages.filter(isUserPrompt).length;
                result.answer_count = messages.filter(isAnswer).length;
                result.answers_after_last_user = answersAfterLastUser.length;
                const lastAnswer = answersAfterLastUser.length > 0
                    ? answersAfterLastUser[answersAfterLastUser.length - 1]
                    : null;
                if (lastAnswer) {{
                    result.last_assistant_id = lastAnswer.id || '';
                    result.last_assistant_status = lastAnswer.status || '';
                    const contentType =
                        (lastAnswer.content && lastAnswer.content.content_type) || '';
                    const parts = (lastAnswer.content && lastAnswer.content.parts) || [];
                    const textParts = parts.filter(
                        (part) => typeof part === 'string' && part.length > 0
                    );
                    if ((contentType === 'text' || contentType === 'code') && textParts.length > 0) {{
                        result.last_assistant_text = textParts.join('\n\n');
                    }}
                }}
                result.ok = true;
            }} catch (error) {{
                result.reason = String((error && error.message) || error);
            }}
            return result;
        }}"#,
        fetch_timeout_ms = BACKEND_RESPONSE_FETCH_TIMEOUT_MS,
    ))
}

fn fetch_backend_response_probe(
    config_path: &str,
    probe_script: &str,
    deadline: Option<McpOperationDeadline>,
) -> Result<BackendResponseProbe, String> {
    let result = call_mcp_tool_with_deadline(
        config_path,
        "evaluate_script",
        serde_json::json!({"function": probe_script}),
        deadline,
    )?;
    parse_script_result(&result).and_then(|value| {
        serde_json::from_value::<BackendResponseProbe>(value)
            .map(|mut probe| {
                let unwrapped = strip_chatgpt_escape_wrapper(&probe.last_assistant_text);
                probe.last_assistant_text = decode_chatgpt_transport_envelope(&unwrapped);
                probe
            })
            .map_err(|error| format!("Backend response probe returned an invalid payload: {error}"))
    })
}

/// Remove ChatGPT's literal-text transport wrapper from a harvested message.
///
/// The ChatGPT client renders text responses through a deferred renderer and
/// transports some answers as literal text wrapped in
/// ``<escape>...</escape>``; the wrapper is a display directive, not part of
/// the answer.  Unwrap only a complete outer pair and keep everything else
/// untouched.
fn strip_chatgpt_escape_wrapper(text: &str) -> String {
    let mut value = text.trim().to_string();
    while let Some(inner) = value
        .strip_prefix("<escape>")
        .and_then(|rest| rest.strip_suffix("</escape>"))
    {
        value = inner.trim().to_string();
    }
    value
}

/// Decode ChatGPT's exact backend-text transport envelope.
///
/// The observed backend response is a JSON object rendered as physical lines:
/// the first line starts with ``{`` and ends in one continuation backslash,
/// every middle line starts with one or more literal ``&#x20;`` prefixes and
/// ends in one continuation backslash, and the final line is exactly ``}``.
/// Only those transport markers are removed.  Partial, mixed-prose, unknown-
/// entity and malformed envelopes are returned byte-for-byte unchanged so the
/// downstream JSON parser can fail closed.
fn decode_chatgpt_transport_envelope(text: &str) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let Some(first) = lines.first() else {
        return text.to_string();
    };
    if lines.len() < 2 || lines.last().copied() != Some("}") {
        return text.to_string();
    }
    if !first.starts_with('{') || trailing_backslash_count(first) != 1 {
        return text.to_string();
    }

    let mut decoded = first[..first.len() - 1].to_string();
    let (mut in_string, _) = scan_json_string_state(&decoded);
    for line in &lines[1..lines.len() - 1] {
        if in_string {
            return text.to_string();
        }
        let (core, entity_count) = strip_transport_prefixes(line);
        if entity_count == 0 || trailing_backslash_count(core) != 1 {
            return text.to_string();
        }
        decoded.push_str(&core[..core.len() - 1]);
        (in_string, _) = scan_json_string_state(&decoded);
    }
    if in_string {
        return text.to_string();
    }
    decoded.push('}');
    decoded
}

fn trailing_backslash_count(value: &str) -> usize {
    value.len() - value.trim_end_matches('\\').len()
}

fn strip_transport_prefixes(line: &str) -> (&str, usize) {
    let mut rest = line;
    let mut count = 0;
    while let Some(stripped) = rest.strip_prefix("&#x20;") {
        rest = stripped;
        count += 1;
    }
    (rest, count)
}

fn scan_json_string_state(value: &str) -> (bool, bool) {
    let mut in_string = false;
    let mut escaped = false;
    for character in value.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
        } else if character == '"' {
            in_string = true;
        }
    }
    (in_string, escaped)
}

fn execute_verified_prompt_submission<Baseline, Upload, BeforeSubmit, Submit>(
    receipt_path: Option<&Path>,
    upload_and_verify: Upload,
    before_submit: BeforeSubmit,
    submit: Submit,
) -> Result<(Baseline, String), String>
where
    Upload: FnOnce() -> Result<(), String>,
    BeforeSubmit: FnOnce() -> Result<Baseline, String>,
    Submit: FnOnce() -> Result<String, PromptSubmissionFailure>,
{
    if upload_and_verify().is_err() {
        if let Some(path) = receipt_path {
            record_session_receipt_event(path, SessionReceiptEvent::AttachmentsFailed)
                .map_err(|_| "附件驗證失敗，且無法安全保存 receipt".to_string())?;
        }
        return Err(ATTACHMENT_VERIFICATION_FAILURE_CODE.to_string());
    }
    if let Some(path) = receipt_path {
        record_session_receipt_event(path, SessionReceiptEvent::AttachmentsVerified)
            .map_err(|_| "附件已驗證，但無法安全保存 receipt；prompt 未送出".to_string())?;
    }

    let baseline = before_submit()?;
    if let Some(path) = receipt_path {
        record_session_receipt_event(path, SessionReceiptEvent::PromptIntentRecorded)
            .map_err(|_| "無法保存 prompt submit intent；prompt 未送出".to_string())?;
    }
    let status = match submit() {
        Ok(status) => status,
        Err(error) => {
            if let Some(path) = receipt_path {
                record_prompt_submission_failure(
                    path,
                    error.disposition,
                    error.response_failure_code,
                )
                .map_err(|_| {
                    "prompt submission 失敗，且無法安全保存 failure receipt；遠端狀態未知"
                        .to_string()
                })?;
            }
            return Err(error.message);
        }
    };
    if let Some(path) = receipt_path {
        record_session_receipt_event(path, SessionReceiptEvent::PromptSubmitted).map_err(|_| {
            "prompt 已可能送出，但無法保存 submitted receipt；遠端狀態未知".to_string()
        })?;
    }
    Ok((baseline, status))
}

fn list_pages(config_path: &str) -> Result<Vec<Page>, String> {
    let list_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
    let text = list_res
        .get("content")
        .and_then(|content| content.as_array())
        .and_then(|array| array.first())
        .and_then(|object| object.get("text"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid list_pages response structure: {:?}", list_res))?;
    Ok(parse_pages(text))
}

/// Build the `new_page` args for the safe isolated new-tab path.
///
/// `background_tab` is the tab-level foreground/background contract and is
/// deliberately independent from the Chrome instance visibility
/// (`--headless`).  A background tab is created through CDP with
/// `background: true`, so the new target is never activated.
fn isolated_new_page_args(url: &str, background_tab: bool) -> Value {
    serde_json::json!({
        "url": url,
        "background": background_tab
    })
}

fn ensure_isolated_provider_tab(
    config_path: &str,
    provider: Provider,
    session_id: &str,
    attachment_summary: &AttachmentSummary,
    expected_output_type: ExpectedOutputType,
    background_tab: bool,
    verbose: bool,
) -> Result<PathBuf, String> {
    let session_id = validate_session_id(session_id)?;
    clear_owned_page();
    let existing_pages = list_pages(config_path)?;
    let existing_ids: std::collections::HashSet<usize> =
        existing_pages.iter().map(|page| page.id).collect();

    if verbose {
        println!(
            "Opening an isolated {} tab; preserving {} existing tab(s)...",
            provider.display_name(),
            existing_pages.len()
        );
    }
    // Use the raw call while the new page is not owned yet. Once the new page
    // id is established, call_mcp_tool enforces the exact binding.
    call_mcp_tool_raw(
        config_path,
        "new_page",
        isolated_new_page_args(provider.home_url(), background_tab),
    )?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut candidate_id: Option<usize> = None;
    while Instant::now() < deadline {
        let pages = list_pages(config_path)?;
        if candidate_id.is_none() {
            let new_ids: Vec<usize> = pages
                .iter()
                .filter(|page| !existing_ids.contains(&page.id))
                .map(|page| page.id)
                .collect();
            if new_ids.len() > 1 {
                return Err(
                    "isolated_new_tab_v1 找到多個未預期的新 page ID；停止以避免誤選分頁"
                        .to_string(),
                );
            }
            candidate_id = new_ids.first().copied();
        }

        let Some(page_id) = candidate_id else {
            thread::sleep(Duration::from_millis(250));
            continue;
        };
        let Some(page) = pages.iter().find(|page| page.id == page_id) else {
            return Err("owned page 在分頁清單中消失；停止，不重用其他分頁".to_string());
        };
        if !provider.owns_url(&page.url) {
            thread::sleep(Duration::from_millis(250));
            continue;
        }

        call_mcp_tool_raw(
            config_path,
            "select_page",
            serde_json::json!({
                "pageId": page_id,
                "bringToFront": !background_tab
            }),
        )?;
        bind_owned_page(&session_id, page_id)?;
        let receipt_path = write_session_receipt(
            provider,
            &session_id,
            attachment_summary.count(),
            attachment_summary.total_bytes,
            expected_output_type,
        )
        .inspect_err(|_| {
            emit_structured_diagnostic(StructuredDiagnosticCode::SessionReceiptFailed);
            clear_owned_page();
        })?;
        if verbose {
            println!(
                "Owned {} page ID {} for session {}.",
                provider.display_name(),
                page_id,
                session_id
            );
        }
        return Ok(receipt_path);
    }

    Err(format!(
        "Timeout waiting for an exact new {} page; no existing tab was reused",
        provider.display_name()
    ))
}

fn ensure_provider_tab(
    config_path: &str,
    provider: Provider,
    force_new: bool,
    background_tab: bool,
    verbose: bool,
) -> Result<(), String> {
    if verbose {
        println!("Checking open Chrome tabs...");
    }
    let list_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;

    let text = list_res
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| format!("Invalid list_pages response structure: {:?}", list_res))?;

    let pages = parse_pages(text);

    if force_new {
        let old_provider_ids: Vec<usize> = pages
            .iter()
            .filter(|p| provider.owns_url(&p.url))
            .map(|p| p.id)
            .collect();

        if verbose {
            println!("Opening a brand new {} session...", provider.display_name());
        }
        call_mcp_tool(
            config_path,
            "new_page",
            serde_json::json!({
                "url": provider.home_url(),
                "background": background_tab
            }),
        )?;

        for id in old_provider_ids {
            if verbose {
                println!(
                    "Closing old {} tab (ID: {})...",
                    provider.display_name(),
                    id
                );
            }
            let _ = call_mcp_tool(
                config_path,
                "close_page",
                serde_json::json!({
                    "pageId": id
                }),
            );
        }

        let refreshed_pages_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
        let refreshed_text = refreshed_pages_res
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|obj| obj.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                format!(
                    "Invalid refreshed list_pages response structure: {:?}",
                    refreshed_pages_res
                )
            })?;
        let refreshed_pages = parse_pages(refreshed_text);

        if let Some(page) = refreshed_pages.iter().find(|p| provider.owns_url(&p.url)) {
            if verbose {
                println!(
                    "Selecting new {} tab (ID: {})...",
                    provider.display_name(),
                    page.id
                );
            }
            call_mcp_tool(
                config_path,
                "select_page",
                serde_json::json!({
                    "pageId": page.id,
                    "bringToFront": !background_tab
                }),
            )?;

            for stale_page in refreshed_pages.iter().filter(|p| p.id != page.id) {
                if verbose {
                    println!("Closing non-selected tab (ID: {})...", stale_page.id);
                }
                let _ = call_mcp_tool(
                    config_path,
                    "close_page",
                    serde_json::json!({
                        "pageId": stale_page.id
                    }),
                );
            }
        }
    } else {
        let provider_pages: Vec<&Page> = pages
            .iter()
            .filter(|page| provider.owns_url(&page.url))
            .collect();

        let provider_page_id = if provider_pages.len() > 1 {
            let mut page_states = Vec::with_capacity(provider_pages.len());
            for page in &provider_pages {
                call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": false
                    }),
                )?;
                let login_state = check_login_status(config_path, provider, verbose)
                    .unwrap_or(LoginState::Unknown);
                page_states.push(PageLoginState {
                    id: page.id,
                    selected: page.selected,
                    login_state,
                });
            }
            preferred_provider_page_id(&page_states)
        } else {
            provider_pages.first().map(|page| page.id)
        };

        match provider_page_id {
            Some(page_id) => {
                let page = provider_pages
                    .iter()
                    .find(|page| page.id == page_id)
                    .ok_or_else(|| "Selected provider page disappeared".to_string())?;
                if verbose {
                    println!(
                        "Found {} tab (ID: {}, selected: {}). Selecting/focusing...",
                        provider.display_name(),
                        page.id,
                        page.selected
                    );
                }
                call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": !background_tab
                    }),
                )?;
            }
            None => {
                // No provider tab. If there is only one blank tab, navigate it. Otherwise open a new page.
                if pages.len() == 1
                    && (pages[0].url == "about:blank"
                        || pages[0].url.contains("new-tab-page")
                        || pages[0].url.contains("chrome://welcome"))
                {
                    if verbose {
                        println!(
                            "Navigating existing blank tab to {}...",
                            provider.display_name()
                        );
                    }
                    call_mcp_tool(
                        config_path,
                        "navigate_page",
                        serde_json::json!({
                            "url": provider.home_url()
                        }),
                    )?;
                } else {
                    if verbose {
                        println!("Opening a new tab for {}...", provider.display_name());
                    }
                    call_mcp_tool(
                        config_path,
                        "new_page",
                        serde_json::json!({
                            "url": provider.home_url(),
                            "background": background_tab
                        }),
                    )?;
                }
            }
        }
    }

    // Wait for the provider composer to be present.
    if verbose {
        println!("Waiting for {} to load...", provider.display_name());
    }
    for attempt in 0..90 {
        if attempt > 0 && attempt % 10 == 0 {
            let page_opt = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))
                .ok()
                .and_then(|res| {
                    res.get("content")
                        .and_then(|c| c.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|obj| obj.get("text"))
                        .and_then(|t| t.as_str())
                        .map(|t| t.to_string())
                })
                .and_then(|text| {
                    parse_pages(&text)
                        .into_iter()
                        .find(|p| provider.owns_url(&p.url))
                });
            if let Some(page) = page_opt {
                let _ = call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": !background_tab
                    }),
                );
            }
        }

        let ready_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": provider.ready_check_js()
            }),
        );
        let ready_res = match ready_res {
            Ok(res) => res,
            Err(e) => {
                if verbose {
                    eprintln!(
                        "Warning: Failed to check {} readiness: {}",
                        provider.display_name(),
                        e
                    );
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        if let Ok(parsed) = parse_script_result(&ready_res) {
            let is_ready = parsed.as_bool().unwrap_or(false);
            if is_ready {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    Err(format!(
        "Timeout waiting for {} page to load",
        provider.display_name()
    ))
}

fn check_login_status(
    config_path: &str,
    provider: Provider,
    verbose: bool,
) -> Result<LoginState, String> {
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": provider.login_signals_js()
        }),
    )?;

    let parsed = parse_script_result(&res)?;
    let signals: LoginSignals = serde_json::from_value(parsed)
        .map_err(|e| format!("Failed to parse login signals: {}", e))?;
    if verbose {
        println!(
            "{} login signals: account={}, auth_control={}, auth_path={}, composer={}, stable={}",
            provider.display_name(),
            signals.account,
            signals.auth_control,
            signals.auth_path,
            signals.composer,
            signals.stable
        );
    }
    Ok(signals.state(provider))
}

fn wait_for_chatgpt_composer(config_path: &str) -> Result<(), String> {
    let script = format!(
        "() => {{ const selectors = {}; const visible = (el) => {{ if (!el) return false; const rect = el.getBoundingClientRect(); const style = getComputedStyle(el); return rect.width > 0 && rect.height > 0 && style.visibility !== 'hidden' && style.display !== 'none'; }}; return selectors.some((selector) => visible(document.querySelector(selector))); }}",
        Provider::ChatGpt.composer_selectors_json()
    );
    let mut consecutive_ready = 0;
    for _ in 0..60 {
        let ready = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": script }),
        )
        .ok()
        .and_then(|response| parse_script_result(&response).ok())
        .and_then(|value| value.as_bool())
            == Some(true);
        if ready {
            consecutive_ready += 1;
            if consecutive_ready >= 6 {
                return Ok(());
            }
        } else {
            consecutive_ready = 0;
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err("ChatGPT composer did not become ready".to_string())
}

fn wait_for_login_completion(
    config_path: &str,
    provider: Provider,
    timeout_seconds: u64,
    verbose: bool,
) -> (LoginState, bool) {
    let timeout = Duration::from_secs(timeout_seconds.max(1));
    let start = Instant::now();
    let display_name = provider.display_name();

    if verbose {
        println!(
            "Waiting for {} login status every second (timeout: {} seconds)...",
            display_name,
            timeout_seconds.max(1)
        );
    } else {
        println!("Waiting for login completion (checking every second)...");
    }

    loop {
        let state = match check_login_status(config_path, provider, verbose) {
            Ok(state) => state,
            Err(e) => {
                if verbose {
                    println!(
                        "Warning: Failed to check {} login status: {}",
                        display_name, e
                    );
                }
                LoginState::Unknown
            }
        };

        if state == LoginState::LoggedIn {
            return (LoginState::LoggedIn, false);
        }

        if start.elapsed() >= timeout {
            return (state, true);
        }

        thread::sleep(Duration::from_secs(1));
    }
}

fn print_chrome_diagnostics(profile_path: &str) {
    let snapshot = inspect_chrome_debug_port(profile_path);
    let recorded_pid = read_chrome_pid().unwrap_or_else(|| "unknown".to_string());

    println!("Chrome diagnostics:");
    println!("  profile: {}", profile_path);
    println!("  recorded PID: {}", recorded_pid);
    println!("  listener PIDs: {:?}", snapshot.listener_pids);
    println!("  ask-bridge owner PIDs: {:?}", snapshot.ask_pids);
    println!(
        "  CDP browser identity recorded: {}",
        snapshot
            .record
            .and_then(|record| record.browser_id)
            .is_some()
    );
}

/// How long to wait for a non-tty stdin to produce its first byte (or EOF)
/// when a prompt argument was already provided. Agent harnesses (Claude Code,
/// Codex) run commands with a pipe they may never close; blocking on EOF hung
/// whole runs (2026-07-11).
const STDIN_PIPE_GRACE: Duration = Duration::from_secs(2);

enum StdinProbe {
    Data,
    Eof,
}

/// Read stdin on a helper thread, signalling the first byte (or EOF) on one
/// channel and the full content on another, so the caller can bound how long
/// it waits for a pipe that might never deliver anything.
fn spawn_stdin_reader() -> (
    std::sync::mpsc::Receiver<StdinProbe>,
    std::sync::mpsc::Receiver<std::io::Result<String>>,
) {
    let (probe_tx, probe_rx) = std::sync::mpsc::channel();
    let (data_tx, data_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut first = [0u8; 1];
        match stdin.read(&mut first) {
            Ok(0) => {
                let _ = probe_tx.send(StdinProbe::Eof);
                let _ = data_tx.send(Ok(String::new()));
            }
            Ok(_) => {
                let _ = probe_tx.send(StdinProbe::Data);
                let mut bytes = vec![first[0]];
                let result = stdin.read_to_end(&mut bytes).and_then(|_| {
                    String::from_utf8(bytes)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
                });
                let _ = data_tx.send(result);
            }
            Err(e) => {
                let _ = probe_tx.send(StdinProbe::Eof);
                let _ = data_tx.send(Err(e));
            }
        }
    });
    (probe_rx, data_rx)
}

/// With a prompt argument in hand piped stdin is an optional supplement: wait
/// up to `grace` for the pipe's first byte, then read a live pipe to EOF as
/// before; a silent pipe (agent harness holding it open) is treated as "no
/// piped input". Without a prompt argument stdin IS the prompt, so wait
/// unbounded exactly like upstream.
fn recv_piped_stdin(
    probe_rx: &std::sync::mpsc::Receiver<StdinProbe>,
    data_rx: &std::sync::mpsc::Receiver<std::io::Result<String>>,
    grace: Duration,
    has_prompt_argument: bool,
) -> std::io::Result<String> {
    if !has_prompt_argument {
        // stdin IS the prompt: wait unbounded like upstream, but after the
        // grace window tell the user what we are blocked on (an agent harness
        // holding the pipe open would otherwise hang here with no diagnostic).
        return match data_rx.recv_timeout(grace) {
            Ok(result) => result,
            Err(_) => {
                eprintln!(
                    "Waiting for a prompt on stdin (pipe is open; close it or pass a prompt argument)..."
                );
                data_rx.recv().unwrap_or(Ok(String::new()))
            }
        };
    }
    match probe_rx.recv_timeout(grace) {
        Ok(_) => data_rx.recv().unwrap_or(Ok(String::new())),
        Err(_) => {
            eprintln!(
                "No piped stdin data within {}s; continuing with the prompt argument only.",
                grace.as_secs()
            );
            Ok(String::new())
        }
    }
}

fn main() {
    if let Err(error) = run_cli() {
        let message = error.to_string();
        if let Some(code) = fallback_structured_diagnostic(
            &message,
            SESSION_RECEIPT_CREATED.load(std::sync::atomic::Ordering::SeqCst),
        ) {
            emit_structured_diagnostic(code);
        }
        eprintln!("Error: {}", message);
        std::process::exit(1);
    }
}

fn atomic_write_text_output(path: &Path, content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("Text output content was empty".to_string());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create output directory: {}", e))?;
    let temp_path = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|e| format!("Failed to create temp output file: {}", e))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write temp output file: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("Failed to restrict temp output file permissions: {}", e))?;
        }
        file.sync_all()
            .map_err(|e| format!("Failed to sync temp output file: {}", e))?;
        drop(file);
        std::fs::rename(&temp_path, path)
            .map_err(|e| format!("Failed to publish output file: {}", e))?;
        let persisted_bytes = std::fs::read(path)
            .map_err(|e| format!("Failed to verify output file readback: {}", e))?;
        if persisted_bytes != content.as_bytes() {
            return Err("Persisted output file bytes did not match written content".to_string());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn build_verified_gemini_markdown_script(
    baseline: &ResponseBaseline,
    identity: &VerifiedResponseIdentity,
) -> Result<String, String> {
    let token_json = serde_json::to_string(&baseline.ownership_token)
        .map_err(|_| "Failed to serialize response ownership token".to_string())?;
    let home_url_json = serde_json::to_string(Provider::Gemini.home_url())
        .map_err(|_| "Failed to serialize Gemini URL".to_string())?;
    let assistant_selector = serde_json::to_string(Provider::Gemini.assistant_selector())
        .map_err(|_| "Failed to serialize Gemini assistant selector".to_string())?;
    let user_selector = serde_json::to_string(Provider::Gemini.user_selector())
        .map_err(|_| "Failed to serialize Gemini user selector".to_string())?;
    let content_selector = serde_json::to_string(Provider::Gemini.response_content_selector())
        .map_err(|_| "Failed to serialize Gemini content selector".to_string())?;
    let expected_json = serde_json::json!({
        "conversation_id": identity.conversation_id,
        "turn_id": identity.turn_id,
        "artifact_ids": identity.artifact_ids,
        "user_count": identity.user_count,
        "assistant_count": identity.assistant_count,
        "dom_signature": identity.dom_signature,
    });
    let expected_str = serde_json::to_string(&expected_json)
        .map_err(|_| "Failed to serialize expected Gemini identity".to_string())?;
    Ok(r#"() => {
        const stopSelectors = __STOP_SELECTORS__;
        const assistantSelector = __ASSISTANT_SELECTOR__;
        const userSelector = __USER_SELECTOR__;
        const contentSelector = __CONTENT_SELECTOR__;
        const expected = __EXPECTED_IDENTITY__;
        const isVisibleControl = (el) => {
            if (!el) return false;
            const style = window.getComputedStyle(el);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
            const rect = el.getBoundingClientRect();
            return rect.width > 0 && rect.height > 0;
        };
        const domSignature = (elements) => {
            let length = 0;
            let hash = 2166136261;
            for (const element of elements || []) {
                const source = element ? (element.innerHTML || '') : '';
                length += source.length;
                for (let index = 0; index < source.length; index += 1) {
                    hash ^= source.charCodeAt(index);
                    hash = Math.imul(hash, 16777619);
                }
            }
            return `${length}:${(hash >>> 0).toString(16)}`;
        };
__CANONICAL_TURN_GROUP_JS__
        const module = undefined;
__GEMINI_TURN_PROJECTION_JS__
        const verifySnapshot = () => {
            let originOk = false;
            try { originOk = window.location.origin === new URL(__PROVIDER_HOME_URL__).origin; } catch (_) { originOk = false; }
            if (window.__ask_bridge_response_owner_v1 !== __TOKEN__ || !originOk) {
                return { ok: false, failure: 'identity_changed', reason: 'ownership_or_origin_mismatch' };
            }
            const conversationId = geminiConversationId(window.location);
            const assistantGroups = turnGroups(assistantSelector);
            const userGroups = turnGroups(userSelector);
            const latestGroup = assistantGroups[assistantGroups.length - 1] || null;
            const contentNodes = latestGroup ? latestGroup.nodes : [];
            const id = geminiTurnIdentity(latestGroup);
            if (isGeminiGenerating(document, latestGroup, stopSelectors, isVisibleControl)) {
                return { ok: false, failure: 'identity_changed', reason: 'still_generating' };
            }
            if (userGroups.length !== expected.user_count || assistantGroups.length !== expected.assistant_count) {
                return { ok: false, failure: 'identity_changed', reason: 'turn_counts_changed' };
            }
            if (!id.turnId || id.turnId !== expected.turn_id || conversationId !== expected.conversation_id) {
                return { ok: false, failure: 'identity_changed', reason: 'turn_identity_mismatch' };
            }
            if (JSON.stringify(id.artifactIds) !== JSON.stringify(expected.artifact_ids || [])) {
                return { ok: false, failure: 'identity_changed', reason: 'artifact_ids_changed' };
            }
            const sig = domSignature(contentNodes);
            if (!sig || sig !== expected.dom_signature) {
                return { ok: false, failure: 'identity_changed', reason: 'dom_signature_changed' };
            }
            return { ok: true, contentNodes };
        };
        const before = verifySnapshot();
        if (!before.ok) return before;
        const chunks = [];
        for (const node of before.contentNodes) {
            const target = contentSelector ? (node.querySelector(contentSelector) || node) : node;
            const chunk = geminiElementToMarkdown(target);
            if (chunk && chunk.trim()) chunks.push(chunk.trim());
        }
        const after = verifySnapshot();
        if (!after.ok) return after;
        const markdown = chunks.join('\n\n').trim();
        if (!markdown) {
            return { ok: false, failure: 'empty', reason: 'empty_markdown' };
        }
        return { ok: true, markdown };
    }"#
    .replace("__STOP_SELECTORS__", Provider::Gemini.stop_button_selectors_json())
    .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
    .replace("__USER_SELECTOR__", &user_selector)
    .replace("__CONTENT_SELECTOR__", &content_selector)
    .replace("__EXPECTED_IDENTITY__", &expected_str)
    .replace("__CANONICAL_TURN_GROUP_JS__", CANONICAL_TURN_GROUP_JS)
    .replace("__GEMINI_TURN_PROJECTION_JS__", include_str!("gemini_turn_projection.js"))
    .replace("__PROVIDER_HOME_URL__", &home_url_json)
    .replace("__TOKEN__", &token_json))
}

fn extract_verified_gemini_markdown(
    config_path: &str,
    verified_response: Option<(&ResponseBaseline, &VerifiedResponseIdentity)>,
    deadline: Option<McpOperationDeadline>,
) -> Result<String, ResponseFailureCode> {
    let Some((baseline, identity)) = verified_response else {
        return Err(ResponseFailureCode::ResponseIdentityChanged);
    };
    if identity.turn_id.trim().is_empty() || identity.conversation_id.trim().is_empty() {
        return Err(ResponseFailureCode::ResponseIdentityChanged);
    }
    let script = build_verified_gemini_markdown_script(baseline, identity)
        .map_err(|_| ResponseFailureCode::TextExtractionFailed)?;
    let res = call_mcp_tool_with_deadline(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": script }),
        deadline,
    )
    .map_err(|_| ResponseFailureCode::TextExtractionFailed)?;
    let value = parse_script_result(&res).map_err(|_| ResponseFailureCode::TextExtractionFailed)?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        if value.get("failure").and_then(Value::as_str) == Some("identity_changed") {
            return Err(ResponseFailureCode::ResponseIdentityChanged);
        }
        return Err(ResponseFailureCode::TextExtractionFailed);
    }
    let markdown = value
        .get("markdown")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    if markdown.trim().is_empty() {
        return Err(ResponseFailureCode::TextExtractionFailed);
    }
    Ok(markdown)
}

fn verify_gemini_text_identity_unchanged(
    config_path: &str,
    probe_script: &str,
    expected: &VerifiedResponseIdentity,
    deadline: Option<McpOperationDeadline>,
) -> Result<(), ResponseFailureCode> {
    let check_res = call_mcp_tool_with_deadline(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": probe_script }),
        deadline,
    )
    .map_err(|_| ResponseFailureCode::ResponseProbeFailed)?;
    let value =
        parse_script_result(&check_res).map_err(|_| ResponseFailureCode::ResponseProbeFailed)?;
    let probe: ResponseDomProbe =
        serde_json::from_value(value).map_err(|_| ResponseFailureCode::ResponseProbeFailed)?;
    if !probe.ownership_token_matches
        || !probe.provider_url_owned
        || probe.user_count != expected.user_count
        || probe.assistant_count != expected.assistant_count
        || probe.conversation_id != expected.conversation_id
        || (!expected.turn_id.is_empty() && probe.turn_id != expected.turn_id)
        || (!expected.artifact_ids.is_empty() && probe.artifact_ids != expected.artifact_ids)
    {
        return Err(ResponseFailureCode::ResponseIdentityChanged);
    }
    Ok(())
}

fn run_cli() -> Result<(), Box<dyn std::error::Error>> {
    let mut cli = Cli::parse();
    if cli.command.is_none() {
        let is_stdin_terminal = io::stdin().is_terminal();
        if is_stdin_terminal && cli.prompt.as_deref() == Some("update") {
            cli.command = Some(Commands::Update);
        }
    }

    let command_verbose = match &cli.command {
        Some(Commands::Get { verbose, .. }) => cli.verbose || *verbose,
        _ => cli.verbose,
    };

    FORWARD_MCP_STDERR.store(command_verbose, std::sync::atomic::Ordering::Relaxed);

    if matches!(cli.command, Some(Commands::Config)) {
        if let Err(e) = run_config_command(cli.provider) {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }

        return Ok(());
    }
    if matches!(cli.command, Some(Commands::Update)) {
        if let Err(e) = run_update_command() {
            eprintln!("Update failed: {}", e);
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(Commands::Capabilities { json }) = &cli.command {
        print_capabilities(*json).map_err(|error| format!("Capabilities failed: {}", error))?;
        return Ok(());
    }

    let provider = match resolve_provider(cli.provider) {
        Ok(provider) => provider,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let safe_session_id = if cli.new_tab_preserve_existing {
        Some(
            cli.session_id
                .as_deref()
                .ok_or_else(|| "--new-tab-preserve-existing 必須搭配 --session-id".to_string())
                .and_then(validate_session_id)?,
        )
    } else {
        None
    };
    if safe_session_id.is_some() && cli.command.is_some() {
        return Err(
            "--new-tab-preserve-existing 只支援直接送出 prompt；subcommand 不會啟用安全分頁模式"
                .into(),
        );
    }
    // Keep the lease alive for the entire invocation, including attachment
    // upload and response polling. Unlocking earlier would let another
    // process steal the selected page between two MCP calls.
    let _provider_lease = if let Some(session_id) = safe_session_id.as_deref() {
        match acquire_provider_lease(provider, session_id) {
            Ok(lease) => Some(lease),
            Err(error) => {
                emit_structured_diagnostic(StructuredDiagnosticCode::LeaseUnavailable);
                eprintln!("Error: {}", error);
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    if let Err(e) = validate_provider_feature_support(provider, &cli) {
        emit_structured_diagnostic(StructuredDiagnosticCode::RuntimePreflightFailed);
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
    let attachment_summary = match summarize_attachments(&cli.images, &cli.files) {
        Ok(summary) => summary,
        Err(error) => {
            emit_structured_diagnostic(StructuredDiagnosticCode::RuntimePreflightFailed);
            eprintln!("Error: {}", error);
            std::process::exit(1);
        }
    };

    if !command_verbose {
        // SAFETY: Called before spawning other threads and before loading MCP config.
        unsafe {
            std::env::remove_var("MCP_DEBUG");
        }
    }
    if std::env::var("MCP_TIMEOUT").is_err() {
        // SAFETY: Called before spawning other threads and before loading MCP config.
        unsafe {
            std::env::set_var("MCP_TIMEOUT", "20");
        }
    }

    let is_terminal = io::stdout().is_terminal();
    let use_glow = is_terminal && is_glow_available();

    let is_headless = match &cli.command {
        Some(Commands::Login) => false, // Force headful only for login command so user can see it to log in
        Some(Commands::Get { .. }) => false, // Default get to headful for debugging by default
        _ => cli.headless, // Respect --headless (defaults to true) for all other commands (including Open)
    };
    let is_login = matches!(cli.command, Some(Commands::Login));
    let chrome_start = chrome_start_mode(is_headless, is_login);

    // Visible (Chrome window) and foreground/background (new provider tab) are
    // separate contracts: `--headless` controls the Chrome instance, while
    // `--background-tab` controls whether provider tabs are created without
    // activation.  Automation defaults to background tabs whenever Chrome runs
    // headless; the interactive login flow also defaults to a background tab
    // because its window only needs to be visible, never activated.  An
    // explicit `--background-tab`/`--background-tab=false` still wins.
    let background_tab = resolve_background_tab(cli.background_tab, is_headless, is_login);

    if matches!(cli.command, Some(Commands::Close)) {
        match try_acquire_chrome_instance_exclusive_lock() {
            Ok(Some(_close_lock)) => {
                let profile_path = match chrome_profile_path() {
                    Ok(path) => path,
                    Err(e) => {
                        eprintln!("Error locating Chrome profile: {}", e);
                        std::process::exit(1);
                    }
                };

                match close_ask_chrome_on_debug_port(&profile_path) {
                    Ok(true) => println!("Closed ask-bridge Chrome browser instance."),
                    Ok(false) => println!("No ask-bridge Chrome browser instance is running."),
                    Err(e) => {
                        eprintln!("Error closing ask-bridge Chrome browser instance: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            Ok(None) => {
                println!(
                    "Skipped closing ask-bridge Chrome: another ask-bridge session is active."
                );
            }
            Err(e) => {
                eprintln!("Error checking active ask-bridge Chrome sessions: {}", e);
                std::process::exit(1);
            }
        }

        return Ok(());
    }

    if let Err(e) = check_node_runtime() {
        emit_structured_diagnostic(StructuredDiagnosticCode::RuntimePreflightFailed);
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    let config_path = match write_mcp_config(!command_verbose, is_headless) {
        Ok(path) => path,
        Err(e) => {
            emit_structured_diagnostic(StructuredDiagnosticCode::RuntimePreflightFailed);
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let _chrome_instance_lock = match acquire_chrome_instance_shared_lock() {
        Ok(lock) => lock,
        Err(e) => {
            emit_structured_diagnostic(StructuredDiagnosticCode::LeaseUnavailable);
            eprintln!("Error acquiring shared Chrome instance lock: {}", e);
            std::process::exit(1);
        }
    };

    if let Err(e) = start_chrome_if_needed(chrome_start, command_verbose) {
        emit_structured_diagnostic(StructuredDiagnosticCode::ChromeStartFailed);
        eprintln!("Error starting Chrome: {}", e);
        std::process::exit(1);
    }

    if let Some(command) = cli.command {
        match command {
            Commands::Open { url } => {
                if let Some(url) = url {
                    let page_provider = Provider::from_url(&url).unwrap_or(provider);
                    if let Err(e) = open_url_tab(
                        &config_path,
                        page_provider,
                        &url,
                        background_tab,
                        command_verbose,
                    ) {
                        eprintln!("Error opening URL: {}", e);
                        std::process::exit(1);
                    }

                    match copy_latest_markdown(&config_path, page_provider) {
                        Ok(markdown) => {
                            if let Some(ref output_path) = cli.output {
                                let _ = std::fs::write(output_path, &markdown).map_err(|e| {
                                    eprintln!("Error writing output file: {}", e);
                                    std::process::exit(1);
                                });
                            }
                            if let Err(e) = render_markdown(&markdown, use_glow) {
                                eprintln!("Error rendering Markdown: {}", e);
                                std::process::exit(1);
                            }
                            let image_result = download_images_from_latest_message(
                                &config_path,
                                page_provider,
                                cli.image_output.as_deref(),
                                None,
                                command_verbose,
                            );
                            match image_result {
                                Ok((0, _)) if cli.image_output.is_some() => {
                                    eprintln!("Error downloading images: no generated image found");
                                    std::process::exit(1);
                                }
                                Err(e) => {
                                    eprintln!("Error downloading images: {}", e);
                                    if cli.image_output.is_some() {
                                        std::process::exit(1);
                                    }
                                }
                                Ok(_) => {}
                            }
                        }
                        Err(e) => {
                            eprintln!("Error copying latest response Markdown: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    if let Err(e) = ensure_provider_tab(
                        &config_path,
                        provider,
                        false,
                        background_tab,
                        command_verbose,
                    ) {
                        eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                        std::process::exit(1);
                    }
                    println!("Successfully opened {}!", provider.display_name());
                }
                return Ok(());
            }
            Commands::Get { url, .. } => {
                let mut page_provider = provider;
                if let Some(url) = url {
                    page_provider = Provider::from_url(&url).unwrap_or(provider);
                    if let Err(e) = open_url_tab(
                        &config_path,
                        page_provider,
                        &url,
                        background_tab,
                        command_verbose,
                    ) {
                        eprintln!("Error opening URL: {}", e);
                        std::process::exit(1);
                    }
                } else {
                    if let Err(e) = ensure_provider_tab(
                        &config_path,
                        provider,
                        false,
                        background_tab,
                        command_verbose,
                    ) {
                        eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                        std::process::exit(1);
                    }
                }

                match copy_latest_markdown(&config_path, page_provider) {
                    Ok(markdown) => {
                        if let Some(ref output_path) = cli.output {
                            let _ = std::fs::write(output_path, &markdown).map_err(|e| {
                                eprintln!("Error writing output file: {}", e);
                                std::process::exit(1);
                            });
                        }
                        if let Err(e) = render_markdown(&markdown, use_glow) {
                            eprintln!("Error rendering Markdown: {}", e);
                            std::process::exit(1);
                        }
                        let image_result = download_images_from_latest_message(
                            &config_path,
                            page_provider,
                            cli.image_output.as_deref(),
                            None,
                            command_verbose,
                        );
                        match image_result {
                            Ok((0, _)) if cli.image_output.is_some() => {
                                eprintln!("Error downloading images: no generated image found");
                                std::process::exit(1);
                            }
                            Err(e) => {
                                eprintln!("Error downloading images: {}", e);
                                if cli.image_output.is_some() {
                                    std::process::exit(1);
                                }
                            }
                            Ok(_) => {}
                        }
                    }
                    Err(e) => {
                        eprintln!("Error copying latest response Markdown: {}", e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            Commands::Login => {
                if let Err(e) = ensure_provider_tab(
                    &config_path,
                    provider,
                    false,
                    background_tab,
                    command_verbose,
                ) {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                // Reusing an instance that an earlier headless automation run
                // started hidden (`open -j`) must not leave the login window
                // invisible.  Unhide it without activating it; the user still
                // decides when to switch to Chrome.
                #[cfg(target_os = "macos")]
                match chrome_profile_path() {
                    Ok(profile_path) => {
                        reveal_ask_bridge_chrome_without_activation(&profile_path, command_verbose)
                    }
                    Err(e) => eprintln!("Warning: Failed to locate Chrome profile: {}", e),
                }
                println!("\n========================================================");
                println!("The login window was opened in the background; your current");
                println!("foreground app keeps focus. Switch to the ask-bridge Chrome");
                println!("window to complete the login manually.");
                println!("The tool will automatically detect when login is complete every second.");
                println!("========================================================\n");

                let (login_state, timed_out) =
                    wait_for_login_completion(&config_path, provider, cli.timeout, command_verbose);

                match (login_state, timed_out) {
                    (LoginState::LoggedIn, _) => println!(
                        "Success: Logged in successfully! You can now use the `ask-bridge` command."
                    ),
                    (LoginState::LoggedOut, true) => println!(
                        "Warning: Login timeout reached ({} seconds). Login still appears incomplete.",
                        cli.timeout
                    ),
                    (LoginState::Unknown, true) => println!(
                        "Warning: Timeout reached ({} seconds). Login status is still unknown; please verify manually.",
                        cli.timeout
                    ),
                    (LoginState::LoggedOut, false) | (LoginState::Unknown, false) => println!(
                        "Warning: Login status changed while waiting. Please verify the result and rerun if needed."
                    ),
                }
                if command_verbose {
                    match chrome_profile_path() {
                        Ok(profile_path) => print_chrome_diagnostics(&profile_path),
                        Err(e) => eprintln!("Warning: Failed to locate Chrome profile: {}", e),
                    }
                }
                return Ok(());
            }
            Commands::SessionProbe { json } => {
                let provider_name = match provider {
                    Provider::ChatGpt => "chatgpt",
                    Provider::Gemini => "gemini",
                    Provider::Claude => "claude",
                };
                let (authenticated, state) =
                    match ensure_provider_tab(&config_path, provider, false, background_tab, false)
                    {
                        Ok(()) => match check_login_status(&config_path, provider, false) {
                            Ok(LoginState::LoggedIn) => (true, "logged_in"),
                            Ok(LoginState::LoggedOut) => (false, "logged_out"),
                            Ok(LoginState::Unknown) => (false, "unknown"),
                            Err(_) => (false, "unknown"),
                        },
                        Err(_) => (false, "unknown"),
                    };
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "authenticated": authenticated,
                            "state": state,
                            "provider": provider_name,
                        })
                    );
                } else if authenticated {
                    println!("{} session probe: authenticated", provider.display_name());
                } else {
                    println!(
                        "{} session probe: authentication not confirmed",
                        provider.display_name()
                    );
                }
                if !authenticated {
                    std::process::exit(1);
                }
                return Ok(());
            }
            Commands::Close => unreachable!("close command is handled before Chrome startup"),
            Commands::Config => unreachable!("config command is handled before Chrome startup"),
            Commands::Update => unreachable!("update command is handled before Chrome startup"),
            Commands::Capabilities { .. } => {
                unreachable!("capabilities is handled before Chrome startup")
            }
            Commands::Dump => {
                let list_res = call_mcp_tool(&config_path, "list_pages", serde_json::json!({}))?;
                println!("All pages: {:?}", list_res);
                if let Err(e) = ensure_provider_tab(
                    &config_path,
                    provider,
                    false,
                    background_tab,
                    command_verbose,
                ) {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                let url_res = call_mcp_tool(
                    &config_path,
                    "evaluate_script",
                    serde_json::json!({
                        "function": "() => window.location.href"
                    }),
                )?;
                println!("Current page URL: {:?}", parse_script_result(&url_res));
                let res = call_mcp_tool(
                    &config_path,
                    "evaluate_script",
                    serde_json::json!({
                        "function": "() => document.body.innerHTML"
                    }),
                )?;
                let html = parse_script_result(&res)?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                std::fs::create_dir_all("target").unwrap();
                std::fs::write("target/dump.html", html)?;
                println!("Dumped HTML to target/dump.html");
                return Ok(());
            }
            Commands::Screenshot => {
                if let Err(e) = ensure_provider_tab(
                    &config_path,
                    provider,
                    false,
                    background_tab,
                    command_verbose,
                ) {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                let res = call_mcp_tool(&config_path, "take_screenshot", serde_json::json!({}))?;

                let mut saved = false;
                if let Some(arr) = res.get("content").and_then(|c| c.as_array()) {
                    for item in arr {
                        if let Some(data) = item
                            .get("type")
                            .filter(|t| t.as_str() == Some("image"))
                            .and_then(|_| item.get("data"))
                            .and_then(|d| d.as_str())
                        {
                            use base64::{Engine as _, engine::general_purpose::STANDARD};
                            match STANDARD.decode(data.trim()) {
                                Ok(bytes) => {
                                    std::fs::create_dir_all("target").unwrap();
                                    std::fs::write("target/screenshot.png", bytes)?;
                                    println!("Saved screenshot to target/screenshot.png");
                                    saved = true;
                                    break;
                                }
                                Err(e) => {
                                    eprintln!("Failed to decode base64 image data: {}", e);
                                }
                            }
                        }
                    }
                }
                if !saved {
                    eprintln!(
                        "Could not find any image item in the tool response content. Full response: {:?}",
                        res
                    );
                }
                return Ok(());
            }
        }
    }

    // Read prompt from arguments and optionally append piped stdin content.
    let mut stdin_prompt = String::new();

    // Check if stdin is a pipe (not a tty)
    if !std::io::stdin().is_terminal() {
        let (probe_rx, data_rx) = spawn_stdin_reader();
        stdin_prompt =
            recv_piped_stdin(&probe_rx, &data_rx, STDIN_PIPE_GRACE, cli.prompt.is_some())?;
    }

    let prompt = match cli.prompt {
        Some(mut p) => {
            if !stdin_prompt.is_empty() {
                p.push_str("\n\n");
                p.push_str(&stdin_prompt);
            }
            p
        }
        None => stdin_prompt,
    };

    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        // No prompt and no command, print help
        let mut cmd = Cli::command();
        if let Some(version) = cmd.get_version() {
            println!("ask-bridge {}", version);
        } else {
            println!("ask-bridge {}", env!("CARGO_PKG_VERSION"));
        }
        cmd.print_help()?;
        println!();
        std::process::exit(0);
    }

    let expected_output_type = if cli.image_output.is_some() {
        ExpectedOutputType::Image
    } else {
        ExpectedOutputType::Text
    };

    let receipt_path = if let Some(session_id) = safe_session_id.as_deref() {
        match ensure_isolated_provider_tab(
            &config_path,
            provider,
            session_id,
            &attachment_summary,
            expected_output_type,
            background_tab,
            command_verbose,
        ) {
            Ok(path) => Some(path),
            Err(error) => {
                emit_structured_diagnostic(diagnostic_for_boundary(
                    StructuredDiagnosticCode::ProviderTabFailed,
                    &error,
                ));
                eprintln!("Error ensuring {} tab: {}", provider.display_name(), error);
                std::process::exit(1);
            }
        }
    } else {
        if let Err(error) = ensure_provider_tab(
            &config_path,
            provider,
            cli.new,
            background_tab,
            command_verbose,
        ) {
            emit_structured_diagnostic(diagnostic_for_boundary(
                StructuredDiagnosticCode::ProviderTabFailed,
                &error,
            ));
            eprintln!("Error ensuring {} tab: {}", provider.display_name(), error);
            std::process::exit(1);
        }
        None
    };

    // Show attached images in the terminal before sending
    if !cli.images.is_empty() {
        for img_path in &cli.images {
            display_image_in_terminal(img_path);
        }
    }

    // Verify login
    match check_login_status(&config_path, provider, command_verbose) {
        Ok(LoginState::LoggedIn) => {}
        Ok(LoginState::LoggedOut) => {
            if matches!(provider, Provider::Gemini | Provider::ChatGpt) && safe_session_id.is_some()
            {
                let failure_code = if provider == Provider::Gemini {
                    GEMINI_AUTH_FAILURE_CODE
                } else {
                    CHATGPT_AUTH_FAILURE_CODE
                };
                if let Some(path) = receipt_path.as_deref() {
                    let _ = record_auth_failed(path, failure_code);
                }
                eprintln!(
                    "Error: {}: {} login state is logged_out.",
                    failure_code,
                    provider.display_name()
                );
            } else {
                eprintln!(
                    "\nError: You are not logged in to {}.",
                    provider.display_name()
                );
                eprintln!(
                    "Please run `ask-bridge --provider {} login` to log in manually first, and then run your query again.\n",
                    provider
                );
            }
            std::process::exit(1);
        }
        Ok(LoginState::Unknown) => {
            if provider == Provider::Gemini && safe_session_id.is_some() {
                if let Some(path) = receipt_path.as_deref() {
                    let _ = record_auth_failed(path, GEMINI_AUTH_FAILURE_CODE);
                }
                eprintln!(
                    "Error: {}: Could not confirm positive Gemini login state in isolated mode.",
                    GEMINI_AUTH_FAILURE_CODE
                );
                std::process::exit(1);
            }
            eprintln!(
                "Warning: Could not confirm the {} account menu. Attempting to proceed...",
                provider.display_name()
            );
        }
        Err(e) => {
            if provider == Provider::Gemini && safe_session_id.is_some() {
                if let Some(path) = receipt_path.as_deref() {
                    let _ = record_auth_failed(path, GEMINI_AUTH_FAILURE_CODE);
                }
                eprintln!(
                    "Error: {}: Failed to verify Gemini login status: {}",
                    GEMINI_AUTH_FAILURE_CODE, e
                );
                std::process::exit(1);
            }
            if command_verbose {
                eprintln!(
                    "Warning: Failed to verify login status: {}. Attempting to proceed...",
                    e
                );
            }
        }
    }

    if provider == Provider::ChatGpt {
        wait_for_chatgpt_composer(&config_path)?;
        ensure_chatgpt_chat_mode(&config_path, command_verbose)?;
    }

    // Switch model if requested (before uploading attachments / typing the prompt).
    // Each --model value is applied in order, so e.g. `--model "GPT-5.5" --model "中等"`
    // first selects the model, then the reasoning level.
    let mut model_selection_outcome = None;
    for m in &cli.model {
        match switch_model(&config_path, provider, m, command_verbose) {
            Ok(outcome) if matches!(provider, Provider::ChatGpt | Provider::Gemini) => {
                model_selection_outcome = Some(outcome);
            }
            Ok(_) => {}
            Err(error) => {
                if matches!(provider, Provider::ChatGpt | Provider::Gemini) {
                    let failure_code = if provider == Provider::Gemini {
                        GEMINI_MODEL_SELECTION_FAILURE_CODE
                    } else {
                        MODEL_SELECTION_FAILURE_CODE
                    };
                    if let Some(path) = receipt_path.as_deref()
                        && let Err(receipt_error) =
                            record_model_selection_failed_for_provider(path, provider)
                    {
                        eprintln!(
                            "Error switching model '{}': {} (receipt failed: {})",
                            m, failure_code, receipt_error
                        );
                        std::process::exit(1);
                    }
                    if provider == Provider::ChatGpt
                        && let Ok(cleanup_json) = serde_json::to_string(m.trim())
                    {
                        best_effort_close_reasoning_menu(&config_path, &cleanup_json);
                    }
                    eprintln!("Error switching model '{}': {}: {}", m, failure_code, error);
                } else {
                    eprintln!("Error switching model '{}': {}", m, error);
                }
                std::process::exit(1);
            }
        }
    }
    if let Some(outcome) = model_selection_outcome
        && let Some(path) = receipt_path.as_deref()
        && let Err(error) = record_model_selection_verified(path, outcome)
    {
        eprintln!(
            "Error recording {}: {}",
            VERIFIED_MODEL_SELECTION_CAPABILITY, error
        );
        std::process::exit(1);
    }

    if provider == Provider::Gemini
        && expected_output_type == ExpectedOutputType::Image
        && !cli.verify_attachments_only
        && let Err(error) = run_gemini_image_tool_check(&config_path, true)
    {
        eprintln!("Error: Gemini image tool pre-upload verification failed: {error}");
        std::process::exit(1);
    }

    // --verify-attachments-only: upload and verify attachments, then exit
    // without typing or submitting a prompt.  Receipt prompt_submission stays
    // not_started.
    if cli.verify_attachments_only {
        match upload_attachments_to_provider(
            &config_path,
            provider,
            &cli.images,
            &cli.files,
            &attachment_summary,
            command_verbose,
        ) {
            Ok((summary, _baseline)) => {
                if let Some(ref probe) = summary {
                    if let Some(path) = receipt_path.as_deref() {
                        // Drive the receipt state machine first so the
                        // additive attachment_probe fields are preserved by
                        // the subsequent write_attachment_probe_receipt call.
                        let _ = record_session_receipt_event(
                            path,
                            SessionReceiptEvent::AttachmentsVerified,
                        );
                        let _ = write_attachment_probe_receipt(path, probe);
                    }
                    println!(
                        "Attachments verified: {} document(s), {} image(s).",
                        probe.expected_documents, probe.expected_images
                    );
                } else {
                    // Documents-only path: still record the verified event.
                    if let Some(path) = receipt_path.as_deref() {
                        let _ = record_session_receipt_event(
                            path,
                            SessionReceiptEvent::AttachmentsVerified,
                        );
                    }
                    println!("Attachments verified (documents only).");
                }
                std::process::exit(0);
            }
            Err(error) => {
                eprintln!("Attachment verification failed: {}", error);
                std::process::exit(1);
            }
        }
    }

    let attachment_baseline_cell: std::cell::RefCell<Option<AttachmentBaseline>> =
        std::cell::RefCell::new(None);
    let submission_result = execute_verified_prompt_submission(
        receipt_path.as_deref(),
        || {
            let (probe_summary, captured_baseline) = upload_attachments_to_provider(
                &config_path,
                provider,
                &cli.images,
                &cli.files,
                &attachment_summary,
                command_verbose,
            )?;
            *attachment_baseline_cell.borrow_mut() = Some(captured_baseline);
            // Persist the additive attachment_probe receipt fields for typed
            // mixed attachment diagnostics.  The receipt's
            // attachment_verification/prompt_submission state machine is
            // still driven by record_session_receipt_event below.
            if let Some(probe) = probe_summary
                && let Some(path) = receipt_path.as_deref()
            {
                let _ = write_attachment_probe_receipt(path, &probe);
            }
            Ok(())
        },
        || {
            if provider == Provider::Gemini && expected_output_type == ExpectedOutputType::Image {
                run_gemini_image_tool_check(&config_path, false)?;
            }
            establish_response_baseline(&config_path, provider)
        },
        || {
            if command_verbose {
                println!("Setting prompt text and submitting...");
            }
            let captured_baseline = attachment_baseline_cell.borrow();
            let expected_document_names = AttachmentExpectations::new(&cli.files, &cli.images)
                .map(|exp| exp.document_names)
                .map_err(|_| {
                    PromptSubmissionFailure::safe("Failed to compute expected document names")
                })?;
            submit_prompt_to_provider(
                &config_path,
                provider,
                &prompt,
                captured_baseline.as_ref(),
                &expected_document_names,
                cli.images.len(),
                provider == Provider::Gemini && expected_output_type == ExpectedOutputType::Image,
                command_verbose,
            )
            .map_err(|error| error.with_context("Text entry or submission failed"))
        },
    );
    let (response_baseline, status) = match submission_result {
        Ok(result) => result,
        Err(error) => {
            return Err(format!("Verified prompt submission failed: {}", error).into());
        }
    };

    if command_verbose {
        println!("Prompt submitted successfully: {}", status);
    }

    if command_verbose {
        println!("Waiting for {} response...", provider.display_name());
    }

    let mut last_markdown = String::new();
    let spinner_frames = vec!["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut spinner_idx = 0;
    let response_deadline = McpOperationDeadline::from_timeout(Duration::from_secs(cli.timeout))?;
    let response_probe_script = build_response_probe_script(provider, &response_baseline)?;
    let mut response_tracker = ResponseCompletionTracker::new_for_provider(
        provider,
        expected_output_type,
        response_baseline.initial_user_count,
        response_baseline.initial_assistant_count,
    );
    // ChatGPT's own conversation backend is authoritative for both rendered
    // text and image turns.  It supplies long text that the background DOM
    // never materialises, and it can prove that an image request finished as
    // text-only without relying on a renderer.
    let backend_probe_script = if provider == Provider::ChatGpt {
        Some(build_backend_response_probe_script(provider)?)
    } else {
        None
    };
    let mut backend_probe_tick: usize = 0;
    let mut backend_image_text_only_id: Option<String> = None;
    let mut backend_image_text_only_polls: usize = 0;
    let mut backend_429_consecutive: u32 = 0;
    let mut backend_429_backoff_until: Option<Instant> = None;
    let response_outcome = loop {
        if is_terminal {
            let frame = spinner_frames[spinner_idx % spinner_frames.len()];
            print!(
                "\r\x1b[1;36m{}\x1b[0m 正在等待 {} 回應...",
                frame,
                provider.display_name()
            );
            io::stdout().flush()?;
            spinner_idx += 1;
        }

        if Instant::now() >= response_deadline.expires_at {
            break response_wait_outcome(response_tracker.timeout());
        }
        let check_res = match call_mcp_tool_with_deadline(
            &config_path,
            "evaluate_script",
            serde_json::json!({"function": response_probe_script.clone()}),
            Some(response_deadline),
        ) {
            Ok(result) => result,
            Err(_) if Instant::now() >= response_deadline.expires_at => {
                break response_wait_outcome(response_tracker.timeout());
            }
            Err(_) => {
                break response_wait_outcome(
                    response_tracker.finish_unknown(ResponseFailureCode::ResponseProbeFailed),
                );
            }
        };
        let probe = match parse_script_result(&check_res)
            .ok()
            .and_then(|value| serde_json::from_value::<ResponseDomProbe>(value).ok())
        {
            Some(probe) => probe,
            None => {
                break response_wait_outcome(
                    response_tracker.finish_unknown(ResponseFailureCode::ResponseProbeFailed),
                );
            }
        };
        let dom_generating = probe.generation_control_visible;
        let dom_loaded_images = probe.loaded_large_image_count;
        let dom_conversation_id = probe.conversation_id.clone();
        match response_tracker.observe(probe) {
            ResponseTrackerDecision::Pending => {}
            terminal => break response_wait_outcome(terminal),
        }
        if expected_output_type == ExpectedOutputType::Image
            && (dom_generating || dom_loaded_images > 0)
        {
            advance_backend_image_text_only_streak(
                &mut backend_image_text_only_id,
                &mut backend_image_text_only_polls,
                false,
                "",
            );
        }
        let backend_poll_allowed = expected_output_type != ExpectedOutputType::Image
            || should_poll_backend_for_image(
                dom_generating,
                dom_loaded_images,
                &dom_conversation_id,
            );
        if expected_output_type == ExpectedOutputType::Image && !backend_poll_allowed {
            backend_probe_tick = 0;
        }

        if let Some(backend_probe_script) = backend_probe_script.as_deref() {
            if backend_poll_allowed {
                backend_probe_tick = backend_probe_tick.saturating_add(1);
                let backend_poll_ticks = if expected_output_type == ExpectedOutputType::Image {
                    BACKEND_IMAGE_RESPONSE_POLL_TICKS
                } else {
                    BACKEND_RESPONSE_POLL_TICKS
                };
                let in_429_backoff =
                    backend_429_backoff_until.is_some_and(|until| Instant::now() < until);
                if backend_probe_tick.is_multiple_of(backend_poll_ticks) && !in_429_backoff {
                    backend_429_backoff_until = None;
                    match fetch_backend_response_probe(
                        &config_path,
                        backend_probe_script,
                        Some(response_deadline),
                    ) {
                        Ok(backend_probe)
                            if !backend_probe.ok
                                && is_backend_rate_limited_reason(&backend_probe.reason) =>
                        {
                            backend_429_consecutive = backend_429_consecutive.saturating_add(1);
                            let backoff = next_backend_429_backoff(backend_429_consecutive);
                            backend_429_backoff_until = Some(Instant::now() + backoff);
                            if command_verbose {
                                eprintln!(
                                    "Backend response probe rate limited; consecutive={} backoff_seconds={}",
                                    backend_429_consecutive,
                                    backoff.as_secs()
                                );
                            }
                            if expected_output_type == ExpectedOutputType::Image {
                                advance_backend_image_text_only_streak(
                                    &mut backend_image_text_only_id,
                                    &mut backend_image_text_only_polls,
                                    false,
                                    "",
                                );
                            }
                        }
                        Ok(backend_probe) => {
                            if backend_probe.ok {
                                backend_429_consecutive = 0;
                                backend_429_backoff_until = None;
                            }
                            if expected_output_type == ExpectedOutputType::Image {
                                let text_only_finished = is_backend_finished_text_without_image(
                                    &backend_probe,
                                    response_baseline.initial_user_count,
                                    dom_generating,
                                    dom_loaded_images,
                                );
                                advance_backend_image_text_only_streak(
                                    &mut backend_image_text_only_id,
                                    &mut backend_image_text_only_polls,
                                    text_only_finished,
                                    &backend_probe.last_assistant_id,
                                );
                                if backend_image_text_only_polls
                                    >= BACKEND_IMAGE_TEXT_ONLY_REQUIRED_POLLS
                                {
                                    break ResponseWaitOutcome::Unknown(
                                        ResponseFailureCode::ProviderRejected,
                                    );
                                }
                            } else {
                                match assess_backend_response_probe(
                                    &backend_probe,
                                    response_baseline.initial_user_count,
                                ) {
                                    BackendResponseDecision::Pending => {}
                                    BackendResponseDecision::Completed(text) => {
                                        break ResponseWaitOutcome::BackendText(text);
                                    }
                                    BackendResponseDecision::Unknown(code) => {
                                        if command_verbose {
                                            eprintln!(
                                                "Backend response probe failed closed: code={} user_count={} answers={} answers_after_last_user={} last_status={}",
                                                code,
                                                backend_probe.user_count,
                                                backend_probe.answer_count,
                                                backend_probe.answers_after_last_user,
                                                backend_probe.last_assistant_status
                                            );
                                        }
                                        break ResponseWaitOutcome::Unknown(code);
                                    }
                                }
                            }
                        }
                        Err(_) if expected_output_type == ExpectedOutputType::Image => {
                            advance_backend_image_text_only_streak(
                                &mut backend_image_text_only_id,
                                &mut backend_image_text_only_polls,
                                false,
                                "",
                            );
                        }
                        Err(_) => {}
                    }
                }
            }
            // A failed backend poll is never terminal on its own: the
            // DOM tracker stays the primary completion signal until the
            // deadline, and a transient fetch error is retried on the
            // next cadence tick.
        }

        let remaining = response_deadline
            .expires_at
            .saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(RESPONSE_POLL_INTERVAL));
    };

    if is_terminal {
        print!("\r\x1b[K");
        io::stdout().flush()?;
    }

    let mut backend_response_text: Option<String> = None;
    let verified_response = match response_outcome {
        ResponseWaitOutcome::Dom(identity) => Some(identity),
        ResponseWaitOutcome::BackendText(text) => {
            if command_verbose {
                println!(
                    "ChatGPT backend conversation reported a finished response ({} bytes).",
                    text.len()
                );
            }
            backend_response_text = Some(text);
            None
        }
        ResponseWaitOutcome::Unknown(code) => {
            if let Some(path) = receipt_path.as_deref() {
                record_session_response_outcome(path, ResponseCompletion::Unknown, 0, Some(code))
                    .map_err(|_| "Response became unknown, but receipt audit failed")?;
            }
            return Err(format!("Provider response completion is unknown ({code})").into());
        }
    };

    let download_result = download_images_from_latest_message(
        &config_path,
        provider,
        cli.image_output.as_deref(),
        verified_response
            .as_ref()
            .map(|identity| (&response_baseline, identity)),
        command_verbose,
    );
    let download_recovery_detail = match &download_result {
        Err(ImageDownloadError::PublishRollbackIncomplete(detail)) => Some(detail.clone()),
        _ => None,
    };
    let (download_result, image_download_source) = match download_result {
        Ok((count, source)) => (Ok(count), source),
        Err(error) => (Err(error), None),
    };
    let downloaded_image_count = if expected_output_type == ExpectedOutputType::Image {
        match enforce_download_contract(expected_output_type, download_result) {
            Ok(count) => count,
            Err(code) => {
                let completion = if code == ResponseFailureCode::ResponseIdentityChanged {
                    ResponseCompletion::Unknown
                } else {
                    ResponseCompletion::Completed
                };
                if let Some(path) = receipt_path.as_deref() {
                    record_session_response_outcome(path, completion, 0, Some(code)).map_err(
                        |_| {
                            format_image_download_receipt_audit_failure(
                                download_recovery_detail.as_deref(),
                            )
                        },
                    )?;
                }
                return Err(format_verified_image_download_failure(
                    code,
                    download_recovery_detail.as_deref(),
                )
                .into());
            }
        }
    } else {
        match download_result {
            Ok(count) => count,
            Err(error) => {
                if command_verbose {
                    eprintln!("Warning: Optional image download failed: {}", error);
                } else if let ImageDownloadError::PublishRollbackIncomplete(detail) = &error {
                    eprintln!("{}", detail);
                }
                0
            }
        }
    };
    let strict_text_completion_gate = expected_output_type == ExpectedOutputType::Text
        && (provider == Provider::Gemini || cli.output.is_some());
    if (expected_output_type == ExpectedOutputType::Image || !strict_text_completion_gate)
        && let Some(path) = receipt_path.as_deref()
    {
        record_session_response_outcome_with_image_source(
            path,
            ResponseCompletion::Completed,
            downloaded_image_count,
            None,
            image_download_source,
        )
        .map_err(|_| "Failed to persist final response receipt")?;
    }

    if let Some(text) = backend_response_text {
        // The backend conversation API already supplied the finished text
        // for this response; the toolbar copy button is skipped entirely so
        // the result never depends on window focus or clipboard state.
        last_markdown = text;
    } else if provider == Provider::Gemini {
        // R6: Gemini formal/isolated queries never read/write the system clipboard;
        // extract verified structured DOM->Markdown locked to the completed turn identity.
        match extract_verified_gemini_markdown(
            &config_path,
            verified_response
                .as_ref()
                .map(|identity| (&response_baseline, identity)),
            Some(response_deadline),
        ) {
            Ok(content) => {
                last_markdown = content;
            }
            Err(code) => {
                if expected_output_type == ExpectedOutputType::Text {
                    if let Some(path) = receipt_path.as_deref() {
                        record_session_response_outcome(
                            path,
                            ResponseCompletion::Unknown,
                            0,
                            Some(code),
                        )
                        .map_err(|_| "Gemini text extraction failed, and receipt audit failed")?;
                    }
                    return Err(format!("Gemini verified text extraction failed ({code})").into());
                }
                if command_verbose {
                    eprintln!(
                        "Warning: Optional accompanying text extraction failed ({}) after verified image download.",
                        code
                    );
                }
            }
        }
    } else {
        if command_verbose {
            println!(
                "Copying final response from {} toolbar...",
                provider.display_name()
            );
        }
        match copy_latest_markdown(&config_path, provider) {
            Ok(content) => {
                last_markdown = content;
            }
            Err(e) => {
                eprintln!(
                    "Error copying response from {} toolbar: {}",
                    provider.display_name(),
                    e
                );
            }
        }
        if expected_output_type == ExpectedOutputType::Text
            && last_markdown.trim().is_empty()
            && let Some(backend_probe_script) = backend_probe_script.as_deref()
            && let Ok(backend_probe) = fetch_backend_response_probe(
                &config_path,
                backend_probe_script,
                Some(response_deadline),
            )
            && let BackendResponseDecision::Completed(text) =
                assess_backend_response_probe(&backend_probe, response_baseline.initial_user_count)
        {
            // The DOM completed but the toolbar copy and DOM scrape both came
            // back empty (for example a lazy renderer plus an unfocused
            // clipboard).  Ask the backend conversation API once more before
            // giving up on the text.
            if command_verbose {
                println!(
                    "Falling back to ChatGPT backend conversation text ({} bytes).",
                    text.len()
                );
            }
            last_markdown = text;
        }
    }

    if strict_text_completion_gate {
        if provider == Provider::Gemini
            && let Some(identity) = verified_response.as_ref()
            && let Err(code) = verify_gemini_text_identity_unchanged(
                &config_path,
                &response_probe_script,
                identity,
                Some(response_deadline),
            )
        {
            if let Some(path) = receipt_path.as_deref() {
                record_session_response_outcome(path, ResponseCompletion::Unknown, 0, Some(code))
                    .map_err(|_| "Text extraction identity drift, and receipt audit failed")?;
            }
            return Err(format!("Verified text response identity changed ({code})").into());
        }
        if last_markdown.trim().is_empty() {
            if let Some(path) = receipt_path.as_deref() {
                record_session_response_outcome(
                    path,
                    ResponseCompletion::Unknown,
                    0,
                    Some(ResponseFailureCode::TextExtractionFailed),
                )
                .map_err(|_| "Text extraction returned empty, and receipt audit failed")?;
            }
            return Err("Text response extraction returned empty content".into());
        }
        if let Some(ref output_path) = cli.output {
            if let Err(err) = atomic_write_text_output(Path::new(output_path), &last_markdown) {
                if let Some(path) = receipt_path.as_deref() {
                    record_session_response_outcome(
                        path,
                        ResponseCompletion::Unknown,
                        0,
                        Some(ResponseFailureCode::TextExtractionFailed),
                    )
                    .map_err(|_| "Output write failed, and receipt audit failed")?;
                }
                return Err(format!("Failed to write verified output file: {}", err).into());
            }
            if command_verbose {
                println!("Successfully wrote Markdown response to {}", output_path);
            }
        }
        if let Some(path) = receipt_path.as_deref() {
            record_session_response_outcome_with_image_source(
                path,
                ResponseCompletion::Completed,
                downloaded_image_count,
                None,
                image_download_source,
            )
            .map_err(|_| "Failed to persist final response receipt")?;
        }
    }

    if let Err(e) = render_markdown(&last_markdown, use_glow) {
        eprintln!("Error rendering Markdown: {}", e);
    }

    // Print the URL link of the current conversation thread
    let url_opt = call_mcp_tool(
        &config_path,
        "evaluate_script",
        serde_json::json!({
            "function": "() => window.location.href"
        }),
    )
    .ok()
    .and_then(|url_val| parse_script_result(&url_val).ok())
    .and_then(|u| u.as_str().map(|s| s.to_string()));

    if let Some(url) = url_opt {
        if is_terminal {
            println!("\n🌐 \x1b[1mThread Link:\x1b[0m \x1b[4;36m{}\x1b[0m", url);
        } else {
            println!("\nThread Link: {}", url);
        }
    }

    if !strict_text_completion_gate && let Some(ref output_path) = cli.output {
        if let Err(e) = std::fs::write(output_path, &last_markdown) {
            eprintln!("Error writing output file: {}", e);
        } else if command_verbose {
            println!("Successfully wrote Markdown response to {}", output_path);
        }
    }

    // WAVE-002: after a verified success, close the exact owned tab. This is a
    // supporting, non-gating step: any failure is sanitised to a warning and
    // never changes the success receipt, downloaded images, output files, or
    // process exit success.
    if let Some(path) = receipt_path.as_deref()
        && let Some(warning) = run_owned_tab_cleanup_warning(&config_path, Some(path))
    {
        eprintln!("{}", warning);
    }

    Ok(())
}
