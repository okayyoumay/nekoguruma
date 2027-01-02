//! The server's tests that need a database, or that run beside the ones that do (ADR-458): one
//! test binary, so the PostgreSQL helper in `support` links once and nextest names one binary.

#[cfg(debug_assertions)]
mod agent_connect;
mod agent_events;
#[cfg(debug_assertions)]
mod agent_fetch;
#[cfg(debug_assertions)]
mod agent_register;
#[cfg(debug_assertions)]
mod agent_upload;
mod agents;
mod annotations;
mod api_spec;
mod approval_tokens;
mod binary;
mod changes;
mod comm_log_requests;
mod comm_log_uploads;
mod comm_logs;
mod confirmation_grace;
mod control;
mod dataset_retention;
mod datasets;
mod documents;
mod downloads;
mod instruction_key;
mod job_cancel;
#[cfg(debug_assertions)]
mod job_end_to_end;
mod job_expiry;
mod job_queue;
mod job_read;
mod job_result;
mod job_retention;
mod jobs;
mod local_users;
mod migrations;
mod object_server;
mod object_server_rustfs;
mod object_server_tls;
mod offline_kit;
mod record_templates;
mod record_verdicts;
mod redeem;
mod registration;
mod retention_settings;
mod serving;
mod session;
mod storage;
mod support;
mod uploads;
mod vin_deletion;
mod work_record_items;
mod work_records;
