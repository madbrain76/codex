//! Shared retry and transport fallback decisions for Responses requests.
//! Required compaction shares sampling's retry policy. Optional post-turn work stays bounded.
//! Content-filter guidance is recorded for sampling requests before retry decisions.
//! Server advice controls timing without extending configured retry limits.

use std::ops::RangeInclusive;
use std::time::Duration;

use crate::client::ModelClientSession;
use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use chrono::DurationRound;
use chrono::TimeDelta;
use chrono::Utc;
use codex_analytics::CompactionPhase;
use codex_client::RetryOperation;
use codex_features::Feature;
use codex_http_client::RetryAfter;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::WarningEvent;
use http::StatusCode;
use tokio::time::Instant;
use tracing::warn;

const LONG_RETRY_WAIT: Duration = Duration::from_secs(10);
const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_POST_TURN_REMOTE_COMPACTION_RETRIES: u64 = 2;

// Connection retries are unbounded, so a host that is simply powered off would otherwise be
// flooded with magic packets. Space them out and cap the interval at a boot timeout.
const INITIAL_WOL_PACKET_INTERVAL: Duration = Duration::from_secs(30);
const MAX_WOL_PACKET_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    LocalCompaction(CompactionPhase),
    RemoteCompactionV2(CompactionPhase),
}

pub(crate) fn terminal_error_event(err: &CodexErr, message_prefix: Option<String>) -> ErrorEvent {
    let mut error_event = err.to_error_event(message_prefix);
    if let CodexErrorDetails::RetryLimit(limit) = err.details()
        && limit.status == StatusCode::TOO_MANY_REQUESTS
    {
        // This message is replayed on resume, so keep the deadline independent of display time.
        if let Some(delay) = err.server_retry_delay().filter(|delay| !delay.is_zero())
            && let Ok(delay) = TimeDelta::from_std(delay)
            && let Some(deadline) = Utc::now().checked_add_signed(delay)
            && let Ok(deadline) = deadline.duration_round_up(TimeDelta::seconds(1))
        {
            let retry_at = deadline.format("%Y-%m-%d %H:%M:%S UTC");
            error_event
                .message
                .push_str(&format!(". Try again at {retry_at}."));
        } else {
            error_event.message.push_str(
                ". Try again later. If this keeps happening, check your provider's rate limits.",
            );
        }
    }
    error_event
}

/// A new generation cannot repair a terminal provider response or settle the
/// previous attempt's bill. Preserve these outcomes across transport retries,
/// same-turn steering, and compaction's fallback to another model.
pub(crate) fn is_terminal_sampling_outcome(error: &CodexErr) -> bool {
    matches!(
        error.details(),
        CodexErrorDetails::ResponseIncomplete(_)
            | CodexErrorDetails::UsageAccountingFailed(_)
            | CodexErrorDetails::SessionBudgetExceeded
            | CodexErrorDetails::APISpendLimitExceeded(_)
            | CodexErrorDetails::GatewaySpendLimitExceeded { .. }
            | CodexErrorDetails::InferenceHookDenied { .. }
    )
}

pub(crate) struct ResponsesStreamRetryState {
    retries: u64,
    connection_retries: u64,
    connection_retry_delay: Duration,
    outage_started_at: Option<Instant>,
    outage_retries: u64,
    wol_next_permit_at: Option<Instant>,
    wol_packet_interval: Duration,
}

impl Default for ResponsesStreamRetryState {
    fn default() -> Self {
        Self {
            retries: 0,
            connection_retries: 0,
            connection_retry_delay: INITIAL_CONNECTION_RETRY_DELAY,
            outage_started_at: None,
            outage_retries: 0,
            wol_next_permit_at: None,
            wol_packet_interval: INITIAL_WOL_PACKET_INTERVAL,
        }
    }
}

impl ResponsesStreamRetryState {
    /// Failed sampling attempts that preceded the next successful response.
    pub(crate) fn retry_count(&self) -> u32 {
        let attempts = self
            .retries
            .saturating_add(self.connection_retries)
            .saturating_add(self.outage_retries);
        u32::try_from(attempts).unwrap_or(u32::MAX)
    }

    /// Consumes one Wake-on-LAN send if enough time has passed since the previous one.
    ///
    /// The first call always grants a permit so a powered-off host starts booting immediately,
    /// then the interval doubles each time, so a machine that is already booting is not hammered
    /// while a machine that never comes back is still pinged on a predictable cadence.
    fn take_wol_packet_permit(&mut self, now: Instant) -> bool {
        if let Some(next_permit_at) = self.wol_next_permit_at
            && now < next_permit_at
        {
            return false;
        }
        self.wol_next_permit_at = Some(now + self.wol_packet_interval);
        self.wol_packet_interval = self
            .wol_packet_interval
            .saturating_mul(2)
            .min(MAX_WOL_PACKET_INTERVAL);
        true
    }
}

/// Server retry advice retained after stream retries are exhausted. The turn ID
/// prevents a reused Guardian session from applying advice from an earlier review.
pub(crate) struct ExhaustedResponseRetry {
    pub(crate) turn_id: String,
    pub(crate) retry_at: Option<tokio::time::Instant>,
}

/// Returns `Ok(())` when the caller should retry the request loop, or the original error when
/// it is terminal or the retry budget is exhausted.
#[tracing::instrument(level = "trace", skip_all, fields(request = ?request))]
pub(crate) async fn handle_response_stream_error(
    retry_state: &mut ResponsesStreamRetryState,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    step_context: &StepContext,
    request: ResponsesStreamRequest,
) -> Result<(), CodexErr> {
    let turn_context = &step_context.turn;
    if matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ContentFilter)
    {
        let model_info = &step_context.settings.model_info;
        let guidance = ContentFilterGuidance {
            text: codex_prompts::ResolvedModelMessages::from_model(model_info)
                .content_filter_guidance()
                .to_string(),
        };
        sess.record_conversation_items(
            turn_context,
            model_info,
            &[ContextualUserFragment::into(guidance)],
        )
        .await;
    }

    // A powered-off inference box refuses connections exactly like a mistyped URL does, so ask its
    // network interface to wake up while the retry policy below keeps dialing. Placed ahead of
    // every retry branch so the host is woken no matter which one handles this error.
    if matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ConnectionFailed(_))
        && !turn_context.session_source.is_internal()
        && !turn_context.provider.info().is_amazon_bedrock()
        && let Some(mac) = turn_context.config.wol_mac
        && retry_state.take_wol_packet_permit(Instant::now())
    {
        crate::wol::wake_host(mac).await;
    }

    let (operation, phase) = match request {
        ResponsesStreamRequest::Sampling => (RetryOperation::Sampling, None),
        ResponsesStreamRequest::LocalCompaction(phase) => {
            (RetryOperation::LocalCompaction, Some(phase))
        }
        ResponsesStreamRequest::RemoteCompactionV2(phase) => {
            (RetryOperation::RemoteCompactionV2, Some(phase))
        }
    };

    // A self-hosted server that is restarting answers with 503s or aborts the stream outright.
    // Keep the turn alive on a flat poll until the configured wall-clock deadline expires, then
    // fall through to the count-based policy so the error is still surfaced.
    if let Some(deadline) = turn_context.provider.info().stream_retry_deadline()
        && matches!(request, ResponsesStreamRequest::Sampling)
        && !turn_context.session_source.is_internal()
        && is_transient_provider_outage(&err)
    {
        let now = Instant::now();
        let elapsed = retry_state
            .outage_started_at
            .map(|started_at| now.saturating_duration_since(started_at))
            .unwrap_or_default();
        if elapsed < deadline {
            if retry_state.outage_started_at.is_none() {
                retry_state.outage_started_at = Some(now);
            }
            retry_state.outage_retries = retry_state.outage_retries.saturating_add(1);
            // Honor the server's own advice when it sends some, but never let it push the next
            // attempt past the end of the configured window. Without advice, poll on a flat
            // interval so a slow model reload is not hammered.
            let remaining = deadline.saturating_sub(elapsed);
            let window_end = now + remaining;
            let default_retry_at = now
                + turn_context
                    .provider
                    .info()
                    .stream_retry_interval()
                    .min(remaining);
            let retry_at = err
                .retry_after()
                .map(RetryAfter::deadline)
                .unwrap_or(default_retry_at)
                .min(window_end);
            let delay = retry_at.saturating_duration_since(now);
            warn!(
                turn_id = %turn_context.sub_id,
                outage_retries = retry_state.outage_retries,
                ?elapsed,
                ?deadline,
                ?delay,
                outage_error = %err,
                "provider could not serve the request; retrying before deadline"
            );
            sess.notify_stream_error(
                turn_context,
                format!("Reconnecting... provider unavailable ({elapsed:?}/{deadline:?})"),
                err,
            )
            .await;
            codex_client::record_retry!(retry_state.outage_retries, delay, operation);
            // Sleep against the absolute deadline so time spent notifying the UI is not counted
            // twice, which would push a server-advised retry later than the server asked.
            tokio::time::sleep_until(retry_at).await;
            return Ok(());
        }
        warn!(
            turn_id = %turn_context.sub_id,
            ?deadline,
            "provider still unavailable after retry deadline"
        );
    }

    let retry_count = retry_state.retries.saturating_add(1);
    let Some(delay) = err.retry_delay(retry_count) else {
        return Err(err);
    };
    let retry_after = err.retry_after();

    let post_turn = matches!(phase, Some(CompactionPhase::PostTurn));
    if turn_context
        .config
        .features
        .enabled(Feature::UnboundedConnectionRetries)
        && !post_turn
        && matches!(err.details(), CodexErrorDetails::ConnectionFailed(_))
        && !turn_context.session_source.is_internal()
        && !turn_context.provider.info().is_amazon_bedrock()
    {
        let retry_delay = retry_state.connection_retry_delay;
        warn!(
            turn_id = %turn_context.sub_id,
            error = %err,
            ?retry_delay,
            "stream connection failed; waiting to retry"
        );
        sess.notify_stream_error(turn_context, "Reconnecting... waiting for network", err)
            .await;
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
        codex_client::record_retry!(retry_state.connection_retries, retry_delay, operation);
        tokio::time::sleep(retry_delay).await;
        retry_state.connection_retry_delay = retry_delay
            .saturating_mul(2)
            .min(MAX_CONNECTION_RETRY_DELAY);
        return Ok(());
    }

    let mut max_retries = turn_context.provider.info().stream_max_retries();
    if post_turn && matches!(request, ResponsesStreamRequest::RemoteCompactionV2(_)) {
        max_retries = max_retries.min(MAX_POST_TURN_REMOTE_COMPACTION_RETRIES);
    }
    let requires_http_fallback = err.requires_http_fallback();
    let switched = (requires_http_fallback || retry_state.retries >= max_retries)
        && client_session.try_switch_fallback_transport(&turn_context.session_telemetry, &err);
    if switched {
        // Changing transport must not bypass the server's retry deadline.
        if let Some(retry_after) = retry_after {
            tokio::time::sleep_until(retry_after.deadline()).await;
        }
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!("Falling back from WebSockets to HTTPS transport. {err:#}"),
            }),
        )
        .await;
    }
    // Another request can already have switched this session to HTTP.
    if switched || requires_http_fallback {
        retry_state.retries = 0;
        return Ok(());
    }

    if retry_state.retries < max_retries {
        retry_state.retries = retry_count;
        log_retry(request, turn_context, &err, retry_count, max_retries, delay);

        // Keep quick reconnects quiet. Explain long server-directed waits before sleeping.
        let first_websocket_retry =
            retry_count == 1 && sess.services.model_client.responses_websocket_enabled();
        let long_first_wait =
            first_websocket_retry && should_report_first_websocket_retry(&err, delay);
        if long_first_wait && matches!(err.details(), CodexErrorDetails::ServerOverloaded) {
            // The normal disconnect notice retains HTTP 429, but loses typed overloads.
            sess.send_event(
                turn_context,
                EventMsg::StreamError(StreamErrorEvent {
                    message: format!("Reconnecting... {retry_count}/{max_retries}"),
                    codex_error_info: Some(err.to_codex_protocol_error()),
                    additional_details: Some(err.to_string()),
                }),
            )
            .await;
        } else if !first_websocket_retry || long_first_wait || cfg!(debug_assertions) {
            sess.notify_stream_error(
                turn_context,
                format!("Reconnecting... {retry_count}/{max_retries}"),
                err,
            )
            .await;
        }
        // Use one clock sample so local backoff telemetry retains the selected delay.
        let now = Instant::now();
        let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
        let delay = retry_at.saturating_duration_since(now);
        codex_client::record_retry!(retry_count, delay, operation);
        tokio::time::sleep_until(retry_at).await;
        return Ok(());
    }

    sess.services
        .thread_extension_data
        .insert(ExhaustedResponseRetry {
            turn_id: turn_context.sub_id.clone(),
            retry_at: retry_after.map(RetryAfter::deadline),
        });
    Err(err)
}

/// Statuses that mean the provider could not serve the request right now rather than rejecting
/// its contents, so spending the retry deadline on them is worthwhile.
const TRANSIENT_SERVER_STATUS_RANGE: RangeInclusive<u16> = 500..=599;

/// Returns whether `err` indicates transient provider unavailability, as opposed to a request
/// that was rejected for its contents. Only transient failures consume the retry deadline.
fn is_transient_provider_outage(err: &CodexErr) -> bool {
    if let Some(status) = err.http_status_code_value() {
        return TRANSIENT_SERVER_STATUS_RANGE.contains(&status);
    }
    matches!(
        err.details(),
        CodexErrorDetails::Stream(..)
            | CodexErrorDetails::ResponseStreamFailed(_)
            | CodexErrorDetails::ConnectionFailed(_)
            | CodexErrorDetails::InternalServerError
            | CodexErrorDetails::ServerOverloaded
            | CodexErrorDetails::PolicyCapacityUnavailable
            | CodexErrorDetails::Timeout
            | CodexErrorDetails::RequestTimeout
    )
}

fn should_report_first_websocket_retry(err: &CodexErr, delay: Duration) -> bool {
    err.retry_after().is_some()
        && delay >= LONG_RETRY_WAIT
        && match err.details() {
            CodexErrorDetails::ServerOverloaded => true,
            CodexErrorDetails::RetryLimit(limit) => limit.status == StatusCode::TOO_MANY_REQUESTS,
            _ => false,
        }
}

fn log_retry(
    request: ResponsesStreamRequest,
    turn_context: &TurnContext,
    err: &CodexErr,
    retries: u64,
    max_retries: u64,
    delay: Duration,
) {
    let error_kind: &'static str = CodexErrKind::from(err).into();
    warn!(
        turn_id = %turn_context.sub_id,
        ?request,
        retries,
        max_retries,
        ?delay,
        error_kind,
        http_status_code = err.http_status_code_value(),
        "retrying response stream"
    );
}

#[cfg(test)]
#[path = "responses_retry_tests.rs"]
mod tests;
