//! Best-effort thread policies used by the content indexer.
//! macOS sets a background QoS class. Linux lowers niceness. Other platforms
//! leave the calling thread's scheduler and I/O policy alone.

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_set_qos_class_self_np(
        qos: libc::c_uint,
        relative_priority: libc::c_int,
    ) -> libc::c_int;
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

/// Sets a background priority, ignoring unsupported policies.
/// macOS uses `QOS_CLASS_BACKGROUND`. Linux sets niceness 10 for this process.
pub fn set_background_qos() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: This only changes the calling thread's QoS; both scalar arguments
        // are the documented QOS_CLASS_BACKGROUND and neutral relative priority.
        let _ = unsafe { pthread_set_qos_class_self_np(0x09, 0) };
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `PRIO_PROCESS` with who 0 targets the calling process only.
        // Niceness 10 lowers CPU priority; `EPERM` is ignored.
        let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    }
}

/// Disables cloud-placeholder materialization and throttles this thread's disk I/O.
pub fn throttle_io() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: These documented scalar policy values affect only the calling
        // thread: VFS_MATERIALIZE_DATALESS_FILES / THREAD / OFF, then DISK /
        // THREAD / THROTTLE. Neither call accepts or dereferences pointers.
        unsafe {
            let _ = setiopolicy_np(3, 1, 1);
            let _ = setiopolicy_np(0, 1, 3);
        }
    }
}
