import type {
	AudioHeaderResult,
	INcmAdapter,
	InternalEventMap,
	TimelineReason,
	TrackCover,
	TrackSnapshot,
} from "@/adapters/adapter";
import { PlayModeController } from "@/adapters/playModeController";
import type {
	AudioInfo,
	PlaybackEventMap,
	PlaybackStatus,
	PlayMode,
	RepeatMode,
	SongInfo,
	TimelineInfo,
	VolumeInfo,
} from "@/types/api";
import {
	CoverManager,
	isSameSong,
	isSameTrackDurationFill,
	type TypedEventListenerOrEventListenerObject,
	TypedEventTarget,
	throttle,
} from "@/utils";
import logger from "@/utils/logger";

// The native session outlives individual adapters.
let nextTrackSeq = 0;

/**
 * Collapse NetEase CDN shard host flips (p1..p4.music.126.net) and scheme/query
 * differences so rotating CDN hosts for the same cover do not re-fetch or republish.
 */
export function normalizeCoverKey(url: string | undefined): string | undefined {
	if (!url) return undefined;
	return url
		.split("?")[0]
		.replace(/^https?:\/\//i, "")
		.replace(/^p\d+\.music\.126\.net\//i, "p.music.126.net/");
}

type AudioDataListener = TypedEventListenerOrEventListenerObject<
	PlaybackEventMap,
	"audioDataUpdate"
>;

export abstract class BaseNcmAdapter
	extends TypedEventTarget<PlaybackEventMap>
	implements INcmAdapter
{
	protected playState: PlaybackStatus = "Paused";
	protected musicDuration = 0;
	protected musicPlayProgress = 0;
	protected volume = 1.0;
	protected isMuted = false;
	protected resolutionSetting = "500";
	protected audioInfo: AudioInfo | null = null;
	/** `audioInfo` 描述的是哪一个音频流，0 表示没有编号 */
	protected audioStream = 0;

	protected readonly coverManager = new CoverManager();
	protected readonly playModeController = new PlayModeController();

	protected lastDispatchedSongId: string | number | null = null;
	protected lastDispatchedCoverUrl: string | undefined = undefined;
	protected currentTrackId: string | null = null;

	public readonly internal = new TypedEventTarget<InternalEventMap>();
	protected trackSeq = 0;
	private currentSong: SongInfo | null = null;
	private trackCover: TrackCover | null = null;

	protected readonly dispatchTimelineThrottled: () => void;
	protected readonly resetTimelineThrottle: () => void;

	protected abstract onAudioDataSubscriptionStarted(): void;
	protected abstract onAudioDataSubscriptionEnded(): void;

	private audioDataListeners = new Set<AudioDataListener>();

	constructor() {
		super();
		[this.dispatchTimelineThrottled, , this.resetTimelineThrottle] = throttle(
			() => this.dispatchTimelineUpdateNow(),
			1000,
		);
	}

	public abstract initialize(): Promise<void>;
	public abstract dispose(): void;

	public abstract getCurrentSongInfo(): SongInfo | null;
	public abstract getPlayMode(): PlayMode;

	public abstract hasNativeSmtcSupport(): boolean;
	public abstract setInternalLogging(enabled: boolean): void;

	public abstract play(): void;
	public abstract pause(): void;
	public abstract nextSong(): void;
	public abstract previousSong(): void;
	public abstract seekTo(positionMs: number): void;
	public abstract setVolume(level: number): void;
	public abstract toggleMute(): void;

	protected abstract applyInternalPlayMode(mode: PlayMode): void;

	public getPlaybackStatus(): PlaybackStatus {
		return this.playState;
	}

	public getTimelineInfo(): TimelineInfo | null {
		if (this.musicDuration > 0) {
			return {
				currentTime: this.musicPlayProgress,
				totalTime: this.musicDuration,
			};
		}
		return null;
	}

	public getVolumeInfo(): VolumeInfo {
		return { volume: this.volume, isMuted: this.isMuted };
	}

	public getCurrentAudioInfo(): AudioInfo | null {
		return this.audioInfo;
	}

	protected updateAudioInfo(info: AudioInfo | null): void {
		if (JSON.stringify(info) === JSON.stringify(this.audioInfo)) return;
		this.audioInfo = info;
		this.dispatch("audioInfoChange", info);
		if (info) {
			this.internal.dispatch("audioInfo", {
				seq: this.trackSeq,
				stream: this.audioStream,
				info,
			});
		}
	}

	/**
	 * 告诉后端这首歌确定读不到规格，音质行可以退回专辑名了
	 */
	protected reportAudioUnavailable(): void {
		if (!this.currentSong) return;
		this.internal.dispatch("audioInfo", {
			seq: this.trackSeq,
			stream: 0,
			info: { ncmId: this.currentSong.ncmId },
		});
	}

	/** 切到新歌时调用，此时 `trackSeq` 已经是新歌的序号 */
	protected onTrackChanged(): void {}

	/** 规格是否还在路上 */
	protected isAudioPending(): boolean {
		return false;
	}

	public getTrackSnapshot(): TrackSnapshot | null {
		const song = this.currentSong;
		if (!song) return null;

		const audio = this.audioInfo?.ncmId === song.ncmId ? this.audioInfo : null;
		return {
			seq: this.trackSeq,
			song,
			audio,
			audioStream: audio ? this.audioStream : 0,
			audioPending: audio === null && this.isAudioPending(),
			status: this.playState,
			positionMs: this.musicPlayProgress,
		};
	}

	public getTrackCover(): TrackCover | null {
		return this.trackCover?.seq === this.trackSeq ? this.trackCover : null;
	}

	public resendPendingRequests(): void {}

	public applyAudioHeader(_result: AudioHeaderResult): void {}

	public setResolution(resolution: string): void {
		this.resolutionSetting = resolution;
	}

	public stop(): void {
		this.pause();
		this.seekTo(0);
	}

	public toggleShuffle(): void {
		const currentMode = this.getPlayMode();
		const nextMode = this.playModeController.getNextShuffleMode(currentMode);
		this.applyInternalPlayMode(nextMode);
	}

	public toggleRepeat(): void {
		const currentMode = this.getPlayMode();
		const nextMode = this.playModeController.getNextRepeatMode(currentMode);
		this.applyInternalPlayMode(nextMode);
	}

	public setRepeatMode(mode: RepeatMode): void {
		const currentMode = this.getPlayMode();
		const nextMode = this.playModeController.getRepeatMode(mode, currentMode);
		this.applyInternalPlayMode(nextMode);
	}

	protected processSongInfoChange(currentSongInfo: SongInfo | null): void {
		if (!currentSongInfo) {
			return;
		}

		const isNewSong =
			!isSameSong(currentSongInfo, this.currentSong) &&
			!isSameTrackDurationFill(currentSongInfo, this.currentSong);

		const currentCoverKey = normalizeCoverKey(currentSongInfo.cover?.url);
		const isCoverChanged = currentCoverKey !== this.lastDispatchedCoverUrl;

		const rawDuration = currentSongInfo.duration;
		const duration =
			typeof rawDuration === "number" &&
			Number.isFinite(rawDuration) &&
			rawDuration > 0
				? rawDuration
				: 0;
		const durationReady = this.musicDuration === 0 && duration > 0;

		if (isNewSong || isCoverChanged || durationReady) {
			this.currentTrackId =
				currentSongInfo.trackId ??
				(currentSongInfo.ncmId > 0 ? String(currentSongInfo.ncmId) : null);
			this.lastDispatchedSongId = currentSongInfo.ncmId;
			this.lastDispatchedCoverUrl = currentCoverKey;

			this.currentSong = currentSongInfo;

			if (isNewSong) {
				this.trackSeq = ++nextTrackSeq;
				this.trackCover = null;
				logger.info(
					`曲目切换: ${currentSongInfo.songName} (trackId: ${this.currentTrackId}, ncmId: ${currentSongInfo.ncmId}, duration: ${currentSongInfo.duration}ms)`,
					"BaseNcmAdapter",
				);
				this.musicPlayProgress = 0;
				this.musicDuration = duration;
				this.onTrackChanged();
			} else if (durationReady) {
				this.musicDuration = duration;
			}

			// 后端不等封面：文字、规格和进度现在就发，封面下载好了再单独补上
			const snapshot = this.getTrackSnapshot();
			if (snapshot) {
				this.internal.dispatch("track", snapshot);
			}

			if (isNewSong || durationReady) {
				this.dispatchTimelineUpdateNow();
			}

			if (!isNewSong && !isCoverChanged) {
				// Avoid aborting an in-flight cover fetch; once it resolves it reads currentSong.
				if (this.trackCover?.seq === this.trackSeq) {
					this.dispatch("songChange", {
						...currentSongInfo,
						cover: this.trackCover.cover,
					});
				}
				return;
			}

			const seq = this.trackSeq;
			this.coverManager
				.getCover(currentSongInfo, this.resolutionSetting)
				.then((result) => {
					const currentSong = this.currentSong;
					// Match by playback seq and normalized cover URL so A->B->A fetches
					// or no-URL microtasks cannot overwrite a newer playback or cover.
					if (
						seq === this.trackSeq &&
						currentSong &&
						normalizeCoverKey(result.songInfo.cover?.url) ===
							normalizeCoverKey(currentSong.cover?.url)
					) {
						this.trackCover = { seq, cover: result.cover };
						this.internal.dispatch("cover", this.trackCover);
						this.dispatch("songChange", {
							...currentSong,
							cover: result.cover,
						});
					}
				})
				.catch((error: Error) => {
					if (error.name === "AbortError") {
						return;
					}

					logger.error(`获取封面时错误: ${error.message}`, "BaseNcmAdapter");
				});
		}
	}

	protected updatePlayState(newState: PlaybackStatus): void {
		if (this.playState !== newState) {
			this.playState = newState;
			this.dispatch("playStateChange", this.playState);
		}
	}

	/**
	 * 判定一次原生进度事件是否属于当前曲目
	 *
	 * playId 形如 "${trackId}_${suffix}"；切歌后旧音频管线仍会短暂推送旧
	 * 曲目的进度，归属不符时必须丢弃，否则会把新曲的进度锚点盖回旧值。
	 * 解析失败或尚未建立曲目标识时按旧行为放行（fail-open）。
	 */
	protected isProgressForCurrentTrack(playId: string | undefined): boolean {
		if (!playId) return true;
		if (
			!this.currentTrackId &&
			(this.lastDispatchedSongId === null || this.lastDispatchedSongId === 0)
		) {
			return true;
		}

		// 从 playId 提取前置 trackId（网易云格式为 ${trackId}_${suffix} 或 ${trackId}|${suffix}）
		const separatorIndex = playId.search(/[_|]/);
		const eventTrackId =
			separatorIndex !== -1 ? playId.slice(0, separatorIndex) : playId;

		// 1. 与当前曲目的内部轨道唯一标识匹配（适用于本地音频 40 位哈希与在线音频纯数字 ID）
		if (this.currentTrackId) {
			if (eventTrackId.toLowerCase() === this.currentTrackId.toLowerCase()) {
				return true;
			}
			if (
				playId.toLowerCase().startsWith(`${this.currentTrackId.toLowerCase()}_`)
			) {
				return true;
			}
		}

		// 2. 与当前曲目的在线 ncmId 匹配（仅当 ncmId 为有效正整数时）
		if (this.lastDispatchedSongId !== null && this.lastDispatchedSongId !== 0) {
			const currentSongIdStr = String(this.lastDispatchedSongId);
			if (
				eventTrackId === currentSongIdStr ||
				playId.startsWith(`${currentSongIdStr}_`)
			) {
				return true;
			}
		}

		logger.debug(
			`丢弃不属于当前曲目的进度事件: playId=${playId}, eventTrackId=${eventTrackId}, currentTrackId=${this.currentTrackId}, ncmId=${this.lastDispatchedSongId}`,
			"BaseNcmAdapter",
		);
		return false;
	}

	protected updateTimeline(currentTime: number, totalTime?: number): void {
		this.musicPlayProgress = currentTime;
		if (totalTime !== undefined && totalTime > 0) {
			this.musicDuration = totalTime;
		}

		this.dispatch("rawTimelineUpdate", {
			currentTime: this.musicPlayProgress,
			totalTime: this.musicDuration,
		});

		this.dispatchTimelineThrottled();
	}

	protected dispatchTimelineUpdateNow(): void {
		this.dispatch("timelineUpdate", {
			currentTime: this.musicPlayProgress,
			totalTime: this.musicDuration,
		});
		this.dispatchInternalTimeline("progress");
	}

	/**
	 * 用户主动跳转。公开的 `timelineUpdate` 不在这里派发（紧随其后的进度事件
	 * 会派发），但后端需要知道这是一次跳转，哪怕只跳了一点点
	 */
	protected dispatchSeek(): void {
		this.dispatchInternalTimeline("seek");
	}

	private dispatchInternalTimeline(reason: TimelineReason): void {
		this.internal.dispatch("timeline", {
			seq: this.trackSeq,
			currentTime: this.musicPlayProgress,
			totalTime: this.musicDuration,
			reason,
		});
	}

	protected updateVolume(volume: number, isMuted: boolean): void {
		if (this.volume !== volume || this.isMuted !== isMuted) {
			this.volume = volume;
			this.isMuted = isMuted;

			this.dispatch("volumeChange", {
				volume: this.volume,
				isMuted: this.isMuted,
			});
		}
	}

	public override addEventListener<T extends keyof PlaybackEventMap & string>(
		type: T,
		listener: TypedEventListenerOrEventListenerObject<
			PlaybackEventMap,
			T
		> | null,
		options?: boolean | AddEventListenerOptions,
	): void {
		super.addEventListener(type, listener, options);

		// 主要是为了让其他插件使用者可以直接 addEventListener("audioDataUpdate", ...)
		// 或者 removeEventListener("audioDataUpdate", ...) 而不需要先调用其他方法
		// 或者用别的特殊通道来开启音频管线和监听音频数据
		if (type === "audioDataUpdate" && listener) {
			const targetListener = listener as AudioDataListener;

			const isNew = !this.audioDataListeners.has(targetListener);
			if (isNew) {
				this.audioDataListeners.add(targetListener);

				if (this.audioDataListeners.size === 1) {
					this.onAudioDataSubscriptionStarted();
				}
			}
		}
	}

	public override removeEventListener<
		T extends keyof PlaybackEventMap & string,
	>(
		type: T,
		callback: TypedEventListenerOrEventListenerObject<
			PlaybackEventMap,
			T
		> | null,
		options?: EventListenerOptions | boolean,
	): void {
		super.removeEventListener(type, callback, options);

		if (type === "audioDataUpdate" && callback) {
			const targetCallback = callback as AudioDataListener;

			if (this.audioDataListeners.has(targetCallback)) {
				this.audioDataListeners.delete(targetCallback);

				if (this.audioDataListeners.size === 0) {
					this.onAudioDataSubscriptionEnded();
				}
			}
		}
	}
}
