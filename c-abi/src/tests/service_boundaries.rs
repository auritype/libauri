//! 服务注入边界与装配根隔离测试（P0-3 依赖治理）
//!
//! 验证三大核心规则：
//! 1. ABI Handler 负责参数校验和调用转发，不负责业务决策。
//! 2. Composition Root 负责创建和组装，不负责业务状态推进。
//! 3. 服务生命周期由明确的 Owner 管理，不能让多个模块同时负责释放和重建。

use std::sync::Arc;

use auri_capabilities::emoji::embedded_catalog;

use super::common::empty_callbacks;
use crate::composition::profile_registry::personalization_for;
use crate::composition::service_registry;
use crate::session::SessionTable;

#[test]
fn test_service_registry_pure_factories() {
    // 规则 2：Service Registry 仅作为纯工厂构造服务，无隐含状态推进
    let decode = service_registry::decode();
    let input = service_registry::input();
    let capability = service_registry::capability();

    // 验证各 trait 服务均可独立运作
    assert!(input.input_state().mode.is_native());
    let _ = decode;
    let _ = capability;
}

#[test]
fn capability_with_catalog_uses_injected_catalog() {
    let catalog = Arc::new(embedded_catalog());
    let capability = service_registry::capability_with_catalog(Arc::clone(&catalog));
    let hits = capability.search_emoji("笑");
    assert!(hits.iter().any(|hit| hit.emoji == "😊"), "{hits:?}");
}

#[test]
fn test_profile_registry_lifecycle_and_ownership() {
    // 规则 3：服务生命周期由明确的 Owner (ProfileRegistry) 统一管理
    let root = tempfile::tempdir().unwrap();
    let habit1 = root.path().join("habit1");
    let history1 = root.path().join("history1");
    let habit1_str = habit1.to_str().unwrap();
    let history1_str = history1.to_str().unwrap();

    // 1. 同一 Profile 路径跨调用必须返回同一全局单例
    let s1 = personalization_for(Some(habit1_str), Some(history1_str));
    let s2 = personalization_for(Some(habit1_str), Some(history1_str));
    assert!(Arc::ptr_eq(&s1, &s2), "同一路径组合必须共享全局单例");
    assert!(
        Arc::ptr_eq(&s1.habit(), &s2.habit()),
        "Habit 适配器必须共享"
    );
    assert!(
        Arc::ptr_eq(&s1.history(), &s2.history()),
        "History 适配器必须共享"
    );

    // 2. 路径组合变化产生新服务实例
    let history2 = root.path().join("history2");
    let history2_str = history2.to_str().unwrap();
    let s3 = personalization_for(Some(habit1_str), Some(history2_str));
    assert!(
        !Arc::ptr_eq(&s1, &s3),
        "路径变更产生新的 PersonalizationService"
    );

    // 3. 细粒度复用保证：未变更的 habit 组件必须被复用，变更的 history 必须重建
    assert!(
        Arc::ptr_eq(&s1.habit(), &s3.habit()),
        "未变更的 Habit 组件必须复用"
    );
    assert!(
        !Arc::ptr_eq(&s1.history(), &s3.history()),
        "变更的 History 组件必须重建"
    );
}

#[test]
fn test_session_table_resource_lifecycle() {
    // 规则 1 & 2：SessionTable 专职管理会话容器与 ID 分配
    let mut table = SessionTable::new();
    assert_eq!(table.len(), 0);
    assert!(table.is_empty());

    let cb = empty_callbacks();
    let sid1 = table.create_session(&cb, core::ptr::null_mut());
    let sid2 = table.create_session_with_identity(
        &cb,
        core::ptr::null_mut(),
        100,
        200,
        crate::abi::AURI_INPUT_METHOD_PINYIN,
    );

    assert_eq!(sid1, 1);
    assert_eq!(sid2, 2);
    assert_eq!(table.len(), 2);

    assert!(table.get(sid1).is_some());
    assert!(table.get_mut(sid2).is_some());
    assert!(table.get(999).is_none());

    // 移除会话
    let removed = table.remove(sid1);
    assert!(removed.is_some());
    assert_eq!(table.len(), 1);
    assert!(table.get(sid1).is_none());
}

#[cfg(all(unix, feature = "uds-ipc"))]
#[test]
fn cloud_transport_fd_ffi_validates_args_and_session() {
    use crate::abi::{AURI_ERR_INVALID_ARG, AURI_ERR_INVALID_SESSION, AURI_SUCCESS};
    use crate::ffi::{auri_create_session, auri_destroy, auri_session_set_cloud_transport_fd};
    use std::os::fd::AsRawFd;

    unsafe {
        assert_eq!(
            auri_session_set_cloud_transport_fd(core::ptr::null_mut(), 1, 3),
            AURI_ERR_INVALID_ARG
        );
        let rt = super::common::mk_runtime();
        assert_eq!(
            auri_session_set_cloud_transport_fd(rt, 4242, -1),
            AURI_ERR_INVALID_SESSION
        );
        let mut sid = 0;
        assert_eq!(auri_create_session(rt, &mut sid), AURI_SUCCESS);
        // Not a socket → INVALID_ARG, and nothing is installed.
        let file = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            auri_session_set_cloud_transport_fd(rt, sid, file.as_raw_fd()),
            AURI_ERR_INVALID_ARG
        );
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(
            auri_session_set_cloud_transport_fd(rt, sid, a.as_raw_fd()),
            AURI_SUCCESS
        );
        // The runtime owns a dup: closing ours must not break it.
        drop(a);
        crate::abi::shim::cloud_mux::reset_transport_source_for_tests();
        auri_destroy(rt);
    }
}
