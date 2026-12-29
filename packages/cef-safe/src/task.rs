use std::{
    mem::size_of,
    panic::{
        AssertUnwindSafe,
        catch_unwind,
    },
    sync::atomic::{
        AtomicUsize,
        Ordering,
    },
};

use cef_sys::{
    _cef_base_ref_counted_t,
    _cef_task_t,
    cef_thread_id_t_TID_RENDERER,
};

use crate::{
    base::CefRefPtr,
    error::{
        CefError,
        CefResult,
    },
    v8::CefV8Context,
    vtable::cef_ref_counted_vtable,
};

/// 一个将 Rust 闭包封装成 CEF 任务的结构体，用于在 Rust 和 CEF 之间传递
#[repr(C)]
struct RustClosureTask {
    cef_task: _cef_task_t,
    /// 需要在 CEF 线程上执行的闭包
    closure: Option<Box<dyn FnOnce() + Send + 'static>>,
    /// 任务执行时需要进入的 V8 上下文（可选；为 `None` 时由闭包自行在渲染线程获取并进入）
    v8_context: Option<CefV8Context>,
    /// 手动实现的原子引用计数
    ref_count: AtomicUsize,
}

mod internal_logic {
    use super::{
        _cef_base_ref_counted_t,
        _cef_task_t,
        AssertUnwindSafe,
        Ordering,
        RustClosureTask,
        catch_unwind,
    };

    pub(super) unsafe fn execute_rust_closure(task: *mut _cef_task_t) {
        let rust_task = unsafe { &mut *task.cast::<RustClosureTask>() };

        if let Some(closure) = rust_task.closure.take() {
            // 使用 AssertUnwindSafe 是因为在 FFI 边界捕获 panic 是安全的；
            // V8ContextScope 的 Drop 在 catch_unwind 内执行，保证 enter/exit 成对调用。
            let _ = catch_unwind(AssertUnwindSafe(|| {
                if let Some(v8_context) = &rust_task.v8_context {
                    let _ = v8_context.with_entered(closure);
                } else {
                    closure();
                }
            }));
        }
    }

    pub(super) unsafe fn base_add_ref(base: *mut _cef_base_ref_counted_t) {
        let task = unsafe { &*base.cast::<RustClosureTask>() };
        task.ref_count.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) unsafe fn base_release(base: *mut _cef_base_ref_counted_t) -> i32 {
        let task_ptr = base.cast::<RustClosureTask>();
        let task = unsafe { &*task_ptr };

        if task.ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            drop(unsafe { Box::from_raw(task_ptr) });
            return 1;
        }
        0
    }

    pub(super) unsafe fn base_has_one_ref(base: *mut _cef_base_ref_counted_t) -> i32 {
        let task = unsafe { &*base.cast::<RustClosureTask>() };
        i32::from(task.ref_count.load(Ordering::Relaxed) == 1)
    }

    pub(super) unsafe fn base_has_at_least_one_ref(base: *mut _cef_base_ref_counted_t) -> i32 {
        let task = unsafe { &*base.cast::<RustClosureTask>() };
        i32::from(task.ref_count.load(Ordering::Relaxed) > 0)
    }
}

cef_ref_counted_vtable!(internal_logic, execute_rust_closure, (task: *mut _cef_task_t) -> ());

fn post_renderer_task<F>(v8_context: Option<CefV8Context>, f: F) -> CefResult<()>
where
    F: FnOnce() + Send + 'static,
{
    let task_runner = unsafe {
        CefRefPtr::from_raw(cef_sys::cef_task_runner_get_for_thread(
            cef_thread_id_t_TID_RENDERER,
        ))
    }
    .map_err(|_| CefError::TaskPostFailed)?;

    let Some(post_task_func) = task_runner.post_task else {
        return Err(CefError::TaskPostFailed);
    };

    let rust_task = Box::new(RustClosureTask {
        cef_task: _cef_task_t {
            base: _cef_base_ref_counted_t {
                size: size_of::<RustClosureTask>(),
                add_ref: Some(base_add_ref),
                release: Some(base_release),
                has_one_ref: Some(base_has_one_ref),
                has_at_least_one_ref: Some(base_has_at_least_one_ref),
            },
            execute: Some(execute_rust_closure),
        },
        closure: Some(Box::new(f)),
        v8_context,
        ref_count: AtomicUsize::new(1),
    });

    let task_ptr = Box::into_raw(rust_task);

    // CEF C API consumes the caller's reference on `task_ptr` even when `post_task` returns 0,
    // releasing it via `base_release`, so never call `Box::from_raw(task_ptr)` on failure.
    let success = unsafe { post_task_func(task_runner.as_raw(), task_ptr.cast()) == 1 };
    if success {
        Ok(())
    } else {
        Err(CefError::TaskPostFailed)
    }
}

/// Posts a closure onto CEF's renderer thread (`TID_RENDERER`) without requiring the caller to hold
/// or drop a `CefV8Context` off-thread.
pub fn renderer_post_task<F>(f: F) -> CefResult<()>
where
    F: FnOnce() + Send + 'static,
{
    post_renderer_task(None, f)
}

/// 将一个 Rust 闭包作为提交到 CEF 的渲染线程，并在指定的 V8 上下文中执行
///
/// # Parameters
/// - `v8_context`: 任务执行时需要进入的 V8 上下文, 函数会取得其所有权并管理其生命周期
/// - `f`: 一个 `FnOnce() + Send + 'static` 闭包，将在 CEF 渲染线程上执行
///
/// # Returns
/// - `Ok(())`: 任务成功提交到 CEF 的任务队列
/// - `Err(CefError::TaskPostFailed)`: 无法获取任务运行器或提交任务失败
///
/// # Example
/// ```no_run
/// use cef_safe::{
///     CefV8Context,
///     renderer_post_task_in_v8_ctx,
/// };
///
/// if let Ok(context) = CefV8Context::current() {
///     let task_result = renderer_post_task_in_v8_ctx(context, || {
///         // 做一些事情...
///     });
///
///     if task_result.is_err() {
///         eprintln!("提交任务失败");
///     }
/// }
/// ```
pub fn renderer_post_task_in_v8_ctx<F>(v8_context: CefV8Context, f: F) -> CefResult<()>
where
    F: FnOnce() + Send + 'static,
{
    post_renderer_task(Some(v8_context), f)
}
