//! auri-capabilities —— P Capability Plane
//!
//! 只产 `CapabilitiesSnapshot` / 阶段注册表 / emoji / QoS / 延迟遥测。
//! 云端增强 dispatcher 在 c-abi 装配层（`abi::shim::{ondevice_worker,cloud_mux}`），
//! 不经本 crate 拉 `auri-ranking` / `auri-neural` / `auri-cloud-ai`。

pub mod emoji;
pub mod latency;
pub mod platform;
pub mod qos;
pub mod registry;
pub mod sensor;
pub mod service;
pub mod symbol;
pub mod trie;

pub use qos::{
    adjustment_for, measure_same_core_contention, set_idle_priority, yield_to_critical,
    ContentionSample, SchedulingAdjustment,
};
pub use sensor::{MockSensor, SysfsBatterySensor};
pub use service::CapabilityServiceAdapter;
