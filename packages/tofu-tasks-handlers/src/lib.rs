//! First-party task handlers: segments, conversation message builder, tool
//! display, stream handler, LLM fallback, commit round, executor and manager
//! domains.

pub mod commit_round;
pub mod conv_message_builder;
pub mod error;
pub mod executor;
pub mod handlers;
pub mod llm_fallback;
pub mod manager;
pub mod manager_events;
pub mod manager_ops;
pub mod pipeline_ops;
pub mod rpc;
pub mod segments;
pub mod stream_handler;
pub mod tool_display;
pub mod wave3_ops;
pub mod wave4_handlers_a;
pub mod wave4_handlers_b;
pub mod wave4_manager;
pub mod wave4_pipeline;
pub mod wave4_stream_llm;
