import type { SongInfo } from "@/types/api";

/**
 * 判断两个歌曲信息是否指向同一首歌。
 *
 * 优先比较内部唯一 trackId；若双方 ncmId 均为有效云端 ID (> 0) 则对比 ncmId；
 * 若为未匹配的本地歌曲（ncmId 为 0 且无 trackId），则对比关键元数据。
 */
export function isSameSong(
	a: SongInfo | null | undefined,
	b: SongInfo | null | undefined,
): boolean {
	if (!a || !b) return a === b;
	if (a.trackId && b.trackId) {
		return a.trackId.toLowerCase() === b.trackId.toLowerCase();
	}
	if (a.ncmId > 0 && b.ncmId > 0) {
		return a.ncmId === b.ncmId;
	}
	return (
		a.songName === b.songName &&
		a.authorName === b.authorName &&
		a.albumName === b.albumName &&
		a.duration === b.duration
	);
}

/**
 * One-way check for delayed duration arrival on an unmatched local track whose
 * previous snapshot had no duration yet. Kept directional so consecutive
 * untagged tracks (duration -> undefined -> new duration) still count as a
 * track switch instead of collapsing transitively.
 */
export function isSameTrackDurationFill(
	next: SongInfo,
	prev: SongInfo | null | undefined,
): boolean {
	if (!prev) return false;
	if (prev.duration && prev.duration > 0) return false;
	if (!next.duration || next.duration <= 0) return false;
	if (next.trackId && prev.trackId) {
		return next.trackId.toLowerCase() === prev.trackId.toLowerCase();
	}
	if (next.ncmId > 0 && prev.ncmId > 0) {
		return next.ncmId === prev.ncmId;
	}
	return (
		next.songName === prev.songName &&
		next.authorName === prev.authorName &&
		next.albumName === prev.albumName
	);
}
