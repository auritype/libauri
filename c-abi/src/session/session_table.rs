//! 会话表管理（Session Table）—— 集中管理运行时多会话实例与 Session ID 分配。
//!
//! 规则（P0-3）：
//! 1. 运行时资源管理：显式负责会话的生命周期管理（创建、查找、销毁），从 Runtime 根分离。
//! 2. 避免逻辑渗透：仅管理 Session 集合容器，不参与会话内部调度或按键事务。

use core::ffi::c_void;
use std::collections::HashMap;

use crate::abi::shim::session::Session;
use crate::abi::{auri_host_callbacks_t, auri_session_id_t};

pub(crate) struct SessionTable {
    pub(crate) sessions: HashMap<auri_session_id_t, Session>,
    pub(crate) next_sid: auri_session_id_t,
}

impl Default for SessionTable {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl SessionTable {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            next_sid: 1,
        }
    }

    /// 创建标准会话并分配 sid
    pub fn create_session(
        &mut self,
        callbacks: *const auri_host_callbacks_t,
        ctx: *mut c_void,
    ) -> auri_session_id_t {
        let sid = self.next_sid;
        self.next_sid += 1;
        self.sessions.insert(sid, Session::new(callbacks, ctx));
        sid
    }

    /// 创建带前端标识的会话并分配 sid
    pub fn create_session_with_identity(
        &mut self,
        callbacks: *const auri_host_callbacks_t,
        ctx: *mut c_void,
        frontend_instance_id: u64,
        seat_or_display_id: u64,
        input_method: u32,
    ) -> auri_session_id_t {
        let sid = self.next_sid;
        self.next_sid += 1;
        self.sessions.insert(
            sid,
            Session::with_identity(
                callbacks,
                ctx,
                frontend_instance_id,
                seat_or_display_id,
                input_method,
            ),
        );
        sid
    }

    /// 按 sid 获取会话不可变引用
    pub fn get(&self, sid: auri_session_id_t) -> Option<&Session> {
        self.sessions.get(&sid)
    }

    /// 按 sid 获取会话可变引用
    pub fn get_mut(&mut self, sid: auri_session_id_t) -> Option<&mut Session> {
        self.sessions.get_mut(&sid)
    }

    /// 销毁指定 sid 的会话
    pub fn remove(&mut self, sid: auri_session_id_t) -> Option<Session> {
        self.sessions.remove(&sid)
    }

    /// 活跃会话数
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// 供只读访问底层表（单测与诊断用）
    pub fn sessions(&self) -> &HashMap<auri_session_id_t, Session> {
        &self.sessions
    }

    /// 供可变访问底层表
    pub fn sessions_mut(&mut self) -> &mut HashMap<auri_session_id_t, Session> {
        &mut self.sessions
    }
}
