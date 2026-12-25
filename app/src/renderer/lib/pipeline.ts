// App-side orchestration of engine jobs (기획서 5.x 흐름).
import type { Settings } from "@ipc/generated/Settings";
import { call, onNotification } from "./rpc";
import { friendly } from "./errors";
import { DEFAULT_SETTINGS } from "../../shared/settings";
import type { QueueThrough } from "@ipc/generated/QueueThrough";
import { sensitivityParams } from "./song";
import { startJob, useJobs } from "@/state/jobs";
import { getProject, updateProjectSettings } from "@/state/projects";
import { toast, useApp } from "@/state/app";
import type { ExportOptions } from "@ipc/generated/ExportOptions";
import { fetchVideo } from "./video";
import { fmtBytes, fmtDurationKo } from "./format";

/** App defaults (설정) as engine settings. */
function defaultSettings(): Partial<Settings> {
  const s = useApp.getState().settings;
  return {
    margin_before: s.marginSec,
    margin_after: s.marginSec,
    video_height: s.videoHeight,
    suggest_mutes: s.suggestMutes,
    mute_fade: s.autoMuteFade,
    mute_gain_db: s.muteGainDb,
    song_fade_in: s.songFadeIn,
    song_fade_out: s.songFadeOut,
    filename_template: s.filenameTemplate.trim() || DEFAULT_SETTINGS.filenameTemplate,
    loudness: s.loudness === null ? null : { target_lufs: s.loudness, true_peak: -1 },
    export_height: s.exportHeight,
    video_bitrate_k: s.exportVideoK,
    audio_bitrate_k: s.exportAudioK,
  };
}

/** App defaults → a new project's settings. false = not saved. */
export function applyDefaultSettings(id: string, extra: Partial<Settings> = {}): Promise<boolean> {
  return updateProjectSettings(id, { ...defaultSettings(), ...extra });
}

/** Put broadcasts in the batch queue, with the app defaults for the projects it creates. */
export async function addToQueue(inputs: string[], through: QueueThrough) {
  await call("queue.add", { inputs, through, settings: defaultSettings(), params: await detectParams() });
}

export async function detectParams() {
  const s = useApp.getState().settings;
  const defaults = await call("detect.default_params", {});
  return sensitivityParams(defaults, s.sensitivity, s.minSongSec);
}

/** 소리 받기 → 곡 찾기 (the second step follows by itself, see [`wireAnalysis`]). */
export async function startAnalysis(id: string, fetchAudio: boolean) {
  if (fetchAudio) {
    const p = getProject(id);
    await startJob("audio.fetch", { id }, { label: p?.source?.platform === "local" ? "소리 꺼내기" : "소리 받기" });
  } else await startJob("detect.run", { id, params: await detectParams() }, { label: "곡 찾기" });
}

/**
 * Songs are looked for whenever audio arrives for a project without a detection, however the
 * fetch was started: first time, [다시 시도], [이어서 하기]. The batch queue runs its own steps.
 */
export function wireAnalysis() {
  onNotification("job.done", (p) => {
    if (p.kind !== "audio.fetch") return;
    const id = p.project_id;
    if (useJobs.getState().queue.some((q) => q.status === "running" && q.project_id === id)) return;
    void (async () => {
      if (!(await call("project.get", { id })).detection) await startAnalysis(id, false);
    })().catch((e) => toast(friendly(e).title, { kind: "error" }));
  });
}

/** Start a job; a refusal is shown (false). */
export function launch(...a: Parameters<typeof startJob>): Promise<boolean> {
  return startJob(...a).then(
    () => true,
    (e) => {
      const f = friendly(e);
      toast(`${f.title} ${f.hint ?? ""}`.trim(), { kind: "error" });
      return false;
    },
  );
}

/**
 * 영상 받기 (+ 나누기 + 멘트 제안) for the given songs: song ± margins, only what is missing
 * (`video.fetch`, process: true separates once the video is in). One song = what the user is
 * looking at (priority now), several = a user request in order.
 */
export async function fetchSongs(id: string, songIds: string[], _label?: string) {
  if (songIds.length === 0) return;
  const plan = await fetchVideo(id, { song_ids: songIds, priority: songIds.length === 1 ? "now" : "user", reason: "song", process: true, quiet: true });
  if (!plan) return;
  if (plan.request_id === null) {
    // all the video is already there (someone else's fetch, or stems were cleaned): separate now (U-16)
    if (await launch("stems.ensure", { id, song_ids: songIds }, { label: "목소리 나누기" })) toast("영상은 이미 있어요. 목소리와 반주를 나눠요.", { kind: "info", ttl: 3000 });
  } else toast(`영상 ${fmtDurationKo(plan.missing_sec)} 분량을 받고 나눠요 · 약 ${fmtBytes(plan.estimated_bytes)}`, { kind: "info", ttl: 3000 });
}

/** "밤새 전부 처리하기": songs → video + stems at batch priority (+ export that waits for its video). */
export async function processAll(id: string, opts: { exportToo: boolean }) {
  const p = getProject(id);
  if (!p) return;
  const s = useApp.getState().settings;
  const songs = p.songs.filter((x) => x.enabled && (!s.onlyReviewedFetch || x.reviewed));
  const ids = songs.map((x) => x.id);
  if (!ids.length) {
    toast("받을 곡이 없어요. 먼저 곡을 확인해 주세요.", { kind: "warn" });
    return;
  }
  const plan = await fetchVideo(id, { song_ids: ids, priority: "batch", reason: "batch", process: true, quiet: true });
  if (!plan) return;
  if (plan.request_id === null && !(await launch("stems.ensure", { id, song_ids: ids }, { label: "목소리 나누기" }))) return;
  let exporting = opts.exportToo;
  if (exporting) {
    const opt: Partial<ExportOptions> = { song_ids: ids, format: "mp4", include_unconfirmed: false, fetch: true };
    exporting = await launch("export.run", { id, ...opt }, { label: `밤새 처리 · 내보내기 ${ids.length}곡` });
  }
  toast(`밤새 처리: 영상 ${ids.length}곡을 받고 나눠요${exporting ? " · 받는 대로 내보내요" : ""}.`, { kind: "info" });
  useApp.setState({ jobsOpen: true });
}
