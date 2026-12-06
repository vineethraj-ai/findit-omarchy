//! `oneshot_helper_test.zig`: external_content ABI reader/helper-writer split.
use findit::{FinditConfig, FinditEngine, FinditErr, findit_engine_free, findit_engine_new};
use findit_engine::engine::{Engine, Options};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
struct Native(*mut FinditEngine);
impl Native {
    fn engine(&self) -> &Engine {
        // SAFETY: findit_engine_new's handle is Arc<Engine>::into_raw cast to
        // FinditEngine. This owner retains it until Drop; the borrow cannot
        // outlive self or race its free.
        unsafe { &*self.0.cast::<Engine>() }
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: this owner frees the successful constructor's handle exactly once.
        unsafe {
            findit_engine_free(self.0);
        }
    }
}
struct Helper(Arc<Engine>);
impl Drop for Helper {
    fn drop(&mut self) {
        self.0.destroy();
    }
}
#[test]
fn external_content_abi_keeps_app_body_read_only_and_sees_helper_commits() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("tree");
    let support = base.join("support");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&support).unwrap();
    fs::write(
        root.join("alpha.txt"),
        b"the quarterly budget needle lives here\n",
    )
    .unwrap();
    fs::write(root.join("beta.txt"), b"unrelated prose about gardening\n").unwrap();
    let root = CString::new(root.as_os_str().as_bytes()).unwrap();
    let support = CString::new(support.as_os_str().as_bytes()).unwrap();
    let roots = [root.as_ptr()];
    let config = FinditConfig {
        roots: roots.as_ptr(),
        root_count: 1,
        app_support_dir: support.as_ptr(),
        persist: true,
        index_content: true,
        external_content: true,
        ..FinditConfig::default()
    };
    let mut error = FinditErr::Io;
    // SAFETY: all config strings, arrays and the writable error slot live
    // through construction, which copies strings; callbacks are absent.
    let pointer = unsafe { findit_engine_new(&config, None, std::ptr::null_mut(), &mut error) };
    assert_eq!(error, FinditErr::Ok);
    assert!(!pointer.is_null());
    let app = Native(pointer);
    let engine = app.engine();
    engine.wait_idle();
    assert!(engine.shared.lock().unwrap().content.is_none());
    {
        let helper = Helper(
            Engine::create(Options {
                app_support_dir: Some(support.as_bytes().to_vec()),
                read_only: true,
                persist: true,
                content_writer: true,
                index_content: true,
                ..Options::new(Vec::new())
            })
            .unwrap(),
        );
        helper.0.wait_idle();
        let result = engine.query(b"content:needle");
        assert_eq!(result.filter_error, 0);
        assert!((0..result.items.len()).any(|i| result.path(i).ends_with(b"alpha.txt")));
        let content = engine.shared.lock().unwrap().content.clone().unwrap();
        assert!(content.read_only);
        assert!(content.thread.lock().unwrap().is_none());
    }
    let names = engine.query(b"alpha");
    assert!((0..names.items.len()).any(|i| names.path(i).ends_with(b"alpha.txt")));
}
