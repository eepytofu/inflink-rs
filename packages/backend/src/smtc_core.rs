use std::sync::{
    LazyLock,
    Mutex,
};

use anyhow::Result;
use cef_safe::{
    CefResult,
    CefV8Context,
    CefV8Value,
    renderer_post_task,
};
use serde::Serialize;
use tracing::{
    debug,
    error,
    info,
    instrument,
    warn,
};
use windows::{
    Foundation::{
        TimeSpan,
        TypedEventHandler,
        Uri,
    },
    Media::{
        AutoRepeatModeChangeRequestedEventArgs,
        MediaPlaybackAutoRepeatMode,
        MediaPlaybackStatus,
        MediaPlaybackType,
        PlaybackPositionChangeRequestedEventArgs,
        ShuffleEnabledChangeRequestedEventArgs,
        SystemMediaTransportControls,
        SystemMediaTransportControlsButton,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{
        DataWriter,
        InMemoryRandomAccessStream,
        RandomAccessStreamReference,
    },
    core::{
        HSTRING,
        Ref,
    },
};

use crate::{
    model::{
        MetadataPayload,
        PlaybackStatus,
        RepeatMode,
    },
    smtc_window::SmtcWindowHost,
};

const HNS_PER_MILLISECOND: f64 = 10_000.0;

static GLOBAL_CALLBACK: LazyLock<Mutex<Option<SmtcCallback>>> = LazyLock::new(|| Mutex::new(None));

struct SmtcCallback {
    v8_context: CefV8Context,
    v8_function: CefV8Value,
}

#[allow(
    clippy::non_send_fields_in_send_ty,
    reason = "已确保使用 renderer_post_task_in_v8_ctx 在正确的线程上执行对这些对象的操作"
)]
unsafe impl Send for SmtcCallback {}

#[derive(Debug)]
struct SmtcHandlerTokens {
    button_pressed: i64,
    shuffle_changed: i64,
    repeat_changed: i64,
    seek_requested: i64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type")]
enum SmtcEvent {
    Play,
    Pause,
    Stop,
    NextSong,
    PreviousSong,
    ToggleShuffle,
    ToggleRepeat,
    Seek {
        position_ms: f64,
    },
    /// 不是 SMTC 的事件, 只是借用同一条回前端的通道
    AudioHeader {
        seq: u64,
        ncm_id: u64,
        md5: String,
        sample_rate: u32,
        bit_depth: Option<u8>,
    },
}

/// 把从缓存文件头读到的规格送回前端
pub fn emit_audio_header(
    seq: u64,
    ncm_id: u64,
    md5: String,
    sample_rate: u32,
    bit_depth: Option<u8>,
) {
    dispatch_event(&SmtcEvent::AudioHeader {
        seq,
        ncm_id,
        md5,
        sample_rate,
        bit_depth,
    });
}

#[derive(Debug)]
pub struct SmtcContext {
    smtc: SystemMediaTransportControls,
    /// 承载会话的隐藏窗口
    ///
    /// 必须声明在 `smtc` 之后: 字段按声明顺序析构, 这样会话窗口会在 SMTC 之后才销毁,
    /// 否则会话里会留下一个已经失效的 HWND。除了 `Drop` 之外不会读它。
    #[allow(dead_code, reason = "只依赖它的 Drop 来收尾会话窗口")]
    window_host: SmtcWindowHost,
    tokens: SmtcHandlerTokens,
}

impl SmtcContext {
    const fn smtc(&self) -> &SystemMediaTransportControls {
        &self.smtc
    }

    fn remove_handlers(&self) -> Result<()> {
        let smtc = self.smtc();
        smtc.RemoveButtonPressed(self.tokens.button_pressed)?;
        smtc.RemoveShuffleEnabledChangeRequested(self.tokens.shuffle_changed)?;
        smtc.RemoveAutoRepeatModeChangeRequested(self.tokens.repeat_changed)?;
        smtc.RemovePlaybackPositionChangeRequested(self.tokens.seek_requested)?;
        Ok(())
    }
}

impl Drop for SmtcContext {
    fn drop(&mut self) {
        if let Err(e) = self.remove_handlers() {
            warn!("销毁 SmtcContext 时移除处理器失败: {e:?}");
        }

        let _ = self.smtc.SetIsEnabled(false);
    }
}

pub fn register_event_callback(v8_function: CefV8Value) {
    let callback_result: CefResult<SmtcCallback> = (|| {
        let v8_context = CefV8Context::current()?;
        Ok(SmtcCallback {
            v8_context,
            v8_function,
        })
    })();

    match GLOBAL_CALLBACK.lock() {
        Ok(mut guard) => match callback_result {
            Ok(cb) => {
                *guard = Some(cb);
                debug!("SMTC 事件回调已成功注册");
            }
            Err(e) => error!("创建回调对象失败: {e:?}"),
        },
        Err(e) => error!("注册回调时锁中毒: {e:?}"),
    }
}

#[instrument]
pub fn unregister_event_callback() {
    match GLOBAL_CALLBACK.lock() {
        Ok(mut guard) => {
            *guard = None;
        }
        Err(e) => {
            warn!("清理 SMTC 回调时锁中毒");
            let mut guard = e.into_inner();
            *guard = None;
        }
    }
}

fn dispatch_event(event: &SmtcEvent) {
    if !matches!(event, SmtcEvent::AudioHeader { .. }) {
        debug!(?event, "分发 SMTC 事件");
    }

    let event_json = match serde_json::to_string(&event) {
        Ok(json) => json,
        Err(e) => {
            error!("序列化SMTC事件失败: {e}");
            return;
        }
    };

    let has_callback = if let Ok(guard) = GLOBAL_CALLBACK.lock() {
        guard.is_some()
    } else {
        error!("SMTC 事件回调锁毒化");
        return;
    };

    if has_callback {
        // Keep all CefV8Context/CefV8Value clones and drops strictly on TID_RENDERER, and drop
        // the mutex guard before invoking JS so re-entrant FFI calls cannot deadlock.
        let post_result = renderer_post_task(move || {
            let callback = {
                let Ok(guard) = GLOBAL_CALLBACK.lock() else {
                    error!("SMTC 事件回调锁在任务中毒化");
                    return;
                };
                guard
                    .as_ref()
                    .map(|cb| (cb.v8_context.clone(), cb.v8_function.clone()))
            };

            let Some((v8_context, v8_function)) = callback else {
                warn!("回调任务执行时，回调函数已不存在");
                return;
            };

            let entered = v8_context.with_entered(|| {
                if !v8_function.is_valid() {
                    warn!("试图派发 SMTC 事件，但回调函数已失效");
                    return;
                }

                match CefV8Value::try_from_str(&event_json) {
                    Ok(arg) => {
                        if let Err(e) = v8_function.execute_function(None, vec![arg]) {
                            error!("JS 回调函数执行失败: {e:?}");
                        }
                    }
                    Err(e) => {
                        error!("创建 V8 字符串参数失败: {e:?}");
                    }
                }
            });

            if entered.is_none() {
                warn!("试图派发 SMTC 事件，但 V8 上下文已失效");
            }
        });

        if post_result.is_err() {
            error!("向渲染线程发送任务失败");
        }
    } else {
        warn!("无法分发 SMTC 事件，因为没有注册回调函数");
    }
}

#[instrument]
pub fn initialize() -> Result<SmtcContext> {
    // 细节见 smtc_window 模块文档: 窗口与消息泵必须同线程, 且不能在 dispatcher 线程上建。
    let (window_host, smtc) = SmtcWindowHost::spawn()?;

    smtc.SetIsEnabled(false)?;
    smtc.SetIsPlayEnabled(true)?;
    smtc.SetIsPauseEnabled(true)?;
    smtc.SetIsStopEnabled(true)?;
    smtc.SetIsNextEnabled(true)?;
    smtc.SetIsPreviousEnabled(true)?;
    debug!("已启用各个 SMTC 控制能力");

    let handler = TypedEventHandler::new(
        move |_sender: Ref<SystemMediaTransportControls>,
              args: Ref<SystemMediaTransportControlsButtonPressedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let button = args.Button()?;
                debug!(?button, "SMTC 按钮被按下");
                let event = match button {
                    SystemMediaTransportControlsButton::Play => SmtcEvent::Play,
                    SystemMediaTransportControlsButton::Pause => SmtcEvent::Pause,
                    SystemMediaTransportControlsButton::Stop => SmtcEvent::Stop,
                    SystemMediaTransportControlsButton::Next => SmtcEvent::NextSong,
                    SystemMediaTransportControlsButton::Previous => SmtcEvent::PreviousSong,
                    _ => return Ok(()),
                };
                dispatch_event(&event);
            }
            Ok(())
        },
    );
    let button_pressed = smtc.ButtonPressed(&handler)?;

    let shuffle_handler = TypedEventHandler::new(
        move |_: Ref<SystemMediaTransportControls>,
              _: Ref<ShuffleEnabledChangeRequestedEventArgs>| {
            debug!("SMTC 请求切换随机播放模式");
            dispatch_event(&SmtcEvent::ToggleShuffle);
            Ok(())
        },
    );
    let shuffle_changed = smtc.ShuffleEnabledChangeRequested(&shuffle_handler)?;

    let repeat_handler = TypedEventHandler::new(
        move |_: Ref<SystemMediaTransportControls>,
              _: Ref<AutoRepeatModeChangeRequestedEventArgs>| {
            debug!("SMTC 请求切换重复播放模式");
            dispatch_event(&SmtcEvent::ToggleRepeat);
            Ok(())
        },
    );
    let repeat_changed = smtc.AutoRepeatModeChangeRequested(&repeat_handler)?;

    let seek_handler = TypedEventHandler::new(
        move |_: Ref<SystemMediaTransportControls>,
              args: Ref<PlaybackPositionChangeRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let position = args.RequestedPlaybackPosition()?;
                let position_ms = (position.duration as f64) / HNS_PER_MILLISECOND;
                debug!(position_ms, "SMTC 请求跳转播放位置");
                dispatch_event(&SmtcEvent::Seek { position_ms });
            }
            Ok(())
        },
    );
    let seek_requested = smtc.PlaybackPositionChangeRequested(&seek_handler)?;

    debug!("SMTC 事件处理器已全部附加");

    let context = SmtcContext {
        smtc,
        window_host,
        tokens: SmtcHandlerTokens {
            button_pressed,
            shuffle_changed,
            repeat_changed,
            seek_requested,
        },
    };

    debug!("SMTC 已初始化");
    Ok(context)
}

#[instrument]
pub fn update_play_state(ctx: &SmtcContext, status: PlaybackStatus) -> Result<()> {
    let win_status = match status {
        PlaybackStatus::Playing => MediaPlaybackStatus::Playing,
        PlaybackStatus::Paused => MediaPlaybackStatus::Paused,
    };

    ctx.smtc().SetPlaybackStatus(win_status)?;
    debug!(?status, "SMTC 播放状态已更新");
    Ok(())
}

fn clamp_timeline_hns(current_ms: f64, total_ms: f64) -> Option<(i64, i64)> {
    if !current_ms.is_finite() || !total_ms.is_finite() {
        return None;
    }
    let total = total_ms.max(0.0);
    let pos = current_ms.clamp(0.0, total);
    Some((
        (pos * HNS_PER_MILLISECOND) as i64,
        (total * HNS_PER_MILLISECOND) as i64,
    ))
}

#[instrument]
pub fn update_timeline(ctx: &SmtcContext, current_ms: f64, total_ms: f64) -> Result<()> {
    let Some((pos_hns, total_hns)) = clamp_timeline_hns(current_ms, total_ms) else {
        return Ok(());
    };

    let props = SystemMediaTransportControlsTimelineProperties::new()?;
    props.SetStartTime(TimeSpan { duration: 0 })?;
    props.SetMinSeekTime(TimeSpan { duration: 0 })?;
    props.SetPosition(TimeSpan { duration: pos_hns })?;
    props.SetMaxSeekTime(TimeSpan {
        duration: total_hns,
    })?;
    props.SetEndTime(TimeSpan {
        duration: total_hns,
    })?;

    ctx.smtc().UpdateTimelineProperties(&props)?;
    Ok(())
}

#[instrument]
pub fn update_play_mode(
    ctx: &SmtcContext,
    is_shuffling: bool,
    repeat_mode: &RepeatMode,
) -> Result<()> {
    let smtc = ctx.smtc();
    smtc.SetShuffleEnabled(is_shuffling)?;

    let repeat_mode_win = match repeat_mode {
        RepeatMode::Track => MediaPlaybackAutoRepeatMode::Track,
        RepeatMode::List => MediaPlaybackAutoRepeatMode::List,
        RepeatMode::None | RepeatMode::AI => MediaPlaybackAutoRepeatMode::None,
    };
    smtc.SetAutoRepeatMode(repeat_mode_win)?;
    Ok(())
}

/// 一次元数据发布时封面该怎么处理
#[derive(Debug, Clone, Copy)]
pub enum Cover<'a> {
    /// 封面还没下载好, 先清空, 免得新歌的标题配着上一首歌的封面
    Pending,
    /// 封面到了。优先用字节, 没有字节或建流失败时退回 URL
    Ready {
        bytes: Option<&'a [u8]>,
        url: Option<&'a str>,
    },
}

/// 创建封面的流引用
///
/// 优先使用前端通过 `ArrayBuffer` 通道直接送来的原始字节, 只有在没有字节、
/// 或者用字节建流失败时, 才退回到封面 URL。
fn create_cover_stream_ref(cover: Cover<'_>) -> Option<RandomAccessStreamReference> {
    let Cover::Ready {
        bytes: cover_bytes,
        url,
    } = cover
    else {
        return None;
    };

    if let Some(bytes) = cover_bytes {
        debug!(
            bytes = bytes.len(),
            "正在用 ArrayBuffer 通道送来的原始字节创建封面"
        );
        if let Some(stream_ref) = create_cover_from_bytes(bytes) {
            return Some(stream_ref);
        }
        warn!("用二进制数据创建封面失败, 回退到封面 URL");
    }

    create_cover_from_url(url)
}

/// 把内存里的图片字节包装成 SMTC 可以消费的随机访问流
fn create_cover_from_bytes(bytes: &[u8]) -> Option<RandomAccessStreamReference> {
    let stream_result: windows::core::Result<RandomAccessStreamReference> = (|| {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream)?;
        writer.WriteBytes(bytes)?;
        writer.StoreAsync()?.join()?;
        writer.DetachStream()?;
        stream.Seek(0)?;
        RandomAccessStreamReference::CreateFromStream(&stream)
    })();

    match stream_result {
        Ok(stream_ref) => Some(stream_ref),
        Err(e) => {
            error!("创建封面内存流失败: {e:?}");
            None
        }
    }
}

fn create_cover_from_url(url: Option<&str>) -> Option<RandomAccessStreamReference> {
    let url = url?;
    debug!("正在从 URL 创建封面引用: {url}");
    let uri = match Uri::CreateUri(&HSTRING::from(url)) {
        Ok(u) => u,
        Err(e) => {
            warn!("创建 URI 失败 ({url}): {e}");
            return None;
        }
    };

    match RandomAccessStreamReference::CreateFromUri(&uri) {
        Ok(stream_ref) => Some(stream_ref),
        Err(e) => {
            warn!("从 URI 创建流引用失败: {e}");
            None
        }
    }
}

#[instrument(skip(cover))]
pub fn update_metadata(
    ctx: &SmtcContext,
    payload: &MetadataPayload,
    cover: Cover<'_>,
) -> Result<()> {
    info!(
        title = %payload.song_name,
        artist = %payload.author_name,
        album = %payload.album_name,
        ncm_id = ?payload.ncm_id,
        "正在更新 SMTC 歌曲元数据"
    );

    let thumbnail_stream_ref = create_cover_stream_ref(cover);

    let smtc = ctx.smtc();
    let updater = smtc.DisplayUpdater()?;
    updater.SetType(MediaPlaybackType::Music)?;

    let props = updater.MusicProperties()?;
    props.SetTitle(&HSTRING::from(&payload.song_name))?;
    props.SetArtist(&HSTRING::from(&payload.author_name))?;
    props.SetAlbumTitle(&HSTRING::from(&payload.album_name))?;

    let genres_collection = props.Genres()?;
    genres_collection.Clear()?;

    // 让部分应用可以精确匹配歌曲
    if let Some(ncm_id) = payload.ncm_id
        && ncm_id > 0
    {
        genres_collection.Append(&HSTRING::from(format!("NCM-{ncm_id}")))?;
    }

    if let Some(stream_ref) = thumbnail_stream_ref.as_ref() {
        updater.SetThumbnail(stream_ref)?;
    } else {
        updater.SetThumbnail(None)?;
        debug!("SMTC 封面已清空");
    }

    updater.Update()?;
    debug!(ncm_id = ?payload.ncm_id, has_cover = thumbnail_stream_ref.is_some(), "SMTC 元数据已发布");
    Ok(())
}

/// 设置会话对系统是否可见
///
/// 本函数是字面量开关, 不做任何校验: "开启时会话里必须已有当前歌的元数据"
/// 是前端 (useBackendConnection) 负责维持的约定 —— 后端只做转发, 元数据与
/// 可见性的时序由前端保证, 出现空白卡片时应到前端查调用时序。
///
/// 会话随 dispatcher 常驻, `DisableSmtc` 只把卡片藏起来而不销毁会话;
/// 隐藏期间元数据、时间线等更新照常写入 (各 `update_*` 不检查启用状态),
/// 保证重新启用时展示的就是当前歌曲。媒体键回调是页面级资源, 不随禁用
/// 注销 —— 隐藏的会话不会收到系统派发的按键。
// The shared callback also delivers audio headers with SMTC hidden.
pub fn set_enabled(ctx: &SmtcContext, enabled: bool) -> Result<()> {
    ctx.smtc.SetIsEnabled(enabled)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_clamps_overshoot_negative_and_rejects_non_finite() {
        assert_eq!(clamp_timeline_hns(f64::NAN, 1000.0), None);
        assert_eq!(clamp_timeline_hns(500.0, f64::INFINITY), None);
        assert_eq!(clamp_timeline_hns(-10.0, -5.0), Some((0, 0)));
        assert_eq!(clamp_timeline_hns(100.0, 0.0), Some((0, 0)));
        assert_eq!(
            clamp_timeline_hns(185_000.0, 180_000.0),
            Some((1_800_000_000, 1_800_000_000))
        );
        assert_eq!(
            clamp_timeline_hns(42_000.0, 180_000.0),
            Some((420_000_000, 1_800_000_000))
        );
    }
}
