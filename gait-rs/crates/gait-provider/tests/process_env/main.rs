//! The gait-provider tests that install process-wide user providers and
//! capture process-wide telemetry; each module is a former standalone target.

mod fake_id;
mod openai_call_span;
mod openai_stream_usage;
mod openai_wire_params;
mod user_provider_end_to_end;
mod wire_call_spans;
