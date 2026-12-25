// S1 홈 + S2 방송 확인 카드.
import { openPath } from "@/lib/files";
import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, ArrowRight, Info, Clipboard, Film, FolderOpen, HardDrive, History, Layers, ListPlus, Mic2, MoreHorizontal, Pin, PinOff, Play, Search, Settings2, Trash2, Users, X } from "lucide-react";
import type { StorageUsage } from "@ipc/generated/StorageUsage";
import { storageAll } from "@/lib/video";
import { openOtherProject } from "@/lib/locations";
import type { Project } from "@ipc/generated/Project";
import type { ProjectSummary } from "@ipc/generated/ProjectSummary";
import type { AudioTrack } from "@ipc/generated/AudioTrack";
import type { Note } from "@ipc/generated/Note";
import { ask, go, openSettings, toast, useApp } from "@/state/app";
import { forgetProject, putProject, refreshList, replaceProject, useProjects } from "@/state/projects";
import { hideInterrupted, KIND_LABEL, resumeInterrupted, useJobs } from "@/state/jobs";
import { call, EngineError } from "@/lib/rpc";
import { friendly, type FriendlyError } from "@/lib/errors";
import { fmtBytes, fmtDate, fmtDurationKo, fmtRelative, fmtTime } from "@/lib/format";
import { platformLabel, projectTitle } from "@/lib/song";
import { addToQueue, startAnalysis, applyDefaultSettings } from "@/lib/pipeline";
import { extractInputs, inputKind } from "@/lib/links";

const VIDEO_EXT = ["mp4", "mkv", "mov", "flv", "ts", "webm", "m4v", "avi", "mka", "m4a", "wav", "mp3", "aac", "flac"];

interface Resolved {
  project: Project;
  existed: boolean;
}

function Thumb({ url, platform, size = "md" }: { url?: string | null; platform?: string | null; size?: "md" | "lg" }) {
  const [err, setErr] = useState(false);
  return (
    <div className={`thumb ${size}`}>
      {url && !err ? <img src={url} alt="" onError={() => setErr(true)} draggable={false} /> : platform === "local" ? <Film size={size === "lg" ? 28 : 18} /> : <Mic2 size={size === "lg" ? 28 : 18} />}
    </div>
  );
}

export function noticeKo(n: Note): string | null {
  const a = n.args ?? {};
  switch (n.code) {
    case "multipart":
      return `이 다시보기는 ${a.parts ?? "여러"}개 파트로 나뉘어 있어요. 지금은 첫 번째 파트만 처리해요.`;
    case "multitrack":
      return `오디오 트랙이 ${a.tracks ?? "여러"}개 있어요. 분석과 내보내기에 쓸 트랙을 위에서 고르세요.`;
    case "audio_only":
      return "영상이 없는 파일이에요. 오디오(WAV·FLAC·MP3)로만 내보낼 수 있어요.";
    default:
      return null;
  }
}

export function trackLabel(t: AudioTrack): string {
  return [`${t.index + 1}번`, t.title, t.language, `${t.codec} ${t.channels}ch`].filter(Boolean).join(" · ");
}

function BroadcastCard({ r, onCancel }: { r: Resolved; onCancel: () => void }) {
  const p = r.project;
  const src = p.source!;
  const settings = useApp((s) => s.settings);
  const heights = [...new Set(src.variants.map((v) => v.height))].sort((a, b) => b - a);
  const tracks = src.audio_tracks ?? [];
  const [track, setTrack] = useState(p.settings.audio_track ?? 0);
  // the best rendition at or below the default (e.g. 1080p on a 1440p SOOP VOD)
  const defaultHeight = (() => {
    const want = settings.videoHeight;
    if (!want) return null;
    const h = heights.find((x) => x <= want) ?? heights[heights.length - 1];
    return h === heights[0] ? null : h;
  })();
  const [height, setHeight] = useState<number | null>(defaultHeight);
  const [busy, setBusy] = useState(false);
  const songs = p.songs.filter((s) => s.enabled);
  const exported = songs.filter((s) => s.export).length;
  const dur = src.duration || 0;
  const local = src.platform === "local";
  const audioMin = local ? Math.max(5, dur / 600) : Math.max(10, dur / 240);
  const hasWork = !!p.audio;

  const start = async () => {
    setBusy(true);
    try {
      // without its settings (audio track, quality) the analysis would run on the wrong ones
      if ((!r.existed || !p.audio) && !(await applyDefaultSettings(p.id, { video_height: height, audio_track: track }))) return;
      go({ name: "workspace", projectId: p.id, mode: "review" });
      if (!p.audio || !p.detection) await startAnalysis(p.id, !p.audio);
    } catch (e) {
      const f = friendly(e);
      toast(`${f.title} ${f.hint ?? ""}`, { kind: "error" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="bcard" onKeyDown={(e) => e.key === "Enter" && !busy && !(e.target as HTMLElement).closest("button") && void start()}>
      <Thumb url={src.catalog.thumbnail} platform={src.platform} size="lg" />
      <div className="bcard-main">
        <div className="bcard-title">{src.title}</div>
        <div className="bcard-meta">
          {src.channel && <span>{src.channel}</span>}
          <span>{platformLabel(src.platform)}</span>
          {src.catalog.published_at && <span>{fmtDate(src.catalog.published_at)}</span>}
          {dur > 0 && <span>길이 {fmtTime(dur, 0, true)}</span>}
          {src.catalog.adult && <span className="tag danger">연령 제한</span>}
        </div>
        {r.existed && hasWork ? (
          <div className="banner accent">
            <History size={15} />
            <span className="grow">
              이 방송은 이미 작업 중이에요 (곡 {songs.length}개{exported ? ` · ${exported}곡 내보냄` : ""}).
            </span>
          </div>
        ) : (
          <div className="bcard-grid">
            {local && tracks.length > 1 && (
              <>
                <span className="label">트랙</span>
                <select className="select sm" value={track} onChange={(e) => setTrack(Number(e.target.value))}>
                  {tracks.map((t) => (
                    <option key={t.index} value={t.index}>
                      {trackLabel(t)}
                    </option>
                  ))}
                </select>
              </>
            )}
            {!local && heights.length > 0 && (
              <>
                <span className="label">화질</span>
                <select className="select sm" value={height ?? ""} onChange={(e) => setHeight(e.target.value ? Number(e.target.value) : null)}>
                  <option value="">{heights[0]}p (최고)</option>
                  {heights.slice(1).map((h) => (
                    <option key={h} value={h}>
                      {h}p
                    </option>
                  ))}
                </select>
              </>
            )}
            <span className="label">예상</span>
            <span>
              소리 {local ? "꺼내기" : "받기"} 약 {fmtDurationKo(audioMin)} → 곡 찾기 약 {fmtDurationKo(Math.max(5, dur / 900))}
            </span>
            <span className="label">공간</span>
            <span className="muted">약 {fmtBytes(Math.max(5e6, dur * 8400))} (영상은 고른 곡만 나중에 받아요)</span>
          </div>
        )}
        {/* coded notices in Korean; `notes` is English log text and stays hidden */}
        {(src.notices ?? []).map(noticeKo).filter(Boolean).map((t) => (
          <div key={t} className="banner info notice">
            <Info size={14} /> <span>{t}</span>
          </div>
        ))}
      </div>
      <div className="bcard-actions">
        <button className="btn ghost" onClick={onCancel} disabled={busy}>
          취소
        </button>
        <button className="btn primary lg" onClick={() => void start()} disabled={busy} autoFocus>
          {r.existed && hasWork ? "이어서 하기" : "시작하기"} <kbd>↵</kbd>
        </button>
      </div>
    </div>
  );
}

function ContinueCard({ s }: { s: ProjectSummary }) {
  const night = (() => {
    const h = new Date(s.updated_at).getHours();
    return h < 7 || h >= 23;
  })();
  const parts = [
    s.unreviewed ? `확인 전 곡 ${s.unreviewed}개` : null,
    s.separated_songs ? `영상 ${s.separated_songs}곡 받음` : null,
    s.unconfirmed_mutes ? `멘트 확인 대기 ${s.unconfirmed_mutes}개` : null,
    s.exported ? `${s.exported}곡 내보냄` : null,
    s.last_error ? `실패: ${KIND_LABEL[s.last_error.kind] ?? s.last_error.kind}` : null,
  ].filter(Boolean);
  const mode = s.unreviewed ? "review" : s.unconfirmed_mutes ? "talk" : "export";
  return (
    <button className="continue-card" onClick={() => go({ name: "workspace", projectId: s.id, mode })}>
      <Thumb url={s.thumbnail} platform={s.platform} />
      <div className="grow">
        <div className="cc-kicker">
          {night ? "🌙 밤사이 완료" : "이어서 할 작업"} · {fmtRelative(s.updated_at)}
        </div>
        <div className="cc-title ellipsis">{s.title || s.id}</div>
        <div className="cc-meta">{parts.join(" · ") || (!s.has_detection ? "곡 찾기 전" : s.songs ? "검수를 마쳤어요" : "곡 없음")}</div>
      </div>
      <span className="btn primary sm">
        이어서 하기 <ArrowRight size={14} />
      </span>
    </button>
  );
}

function ProjectRow({ s, usage, onChanged }: { s: ProjectSummary; usage?: StorageUsage; onChanged: () => void }) {
  const [menu, setMenu] = useState(false);
  const togglePin = async () => {
    setMenu(false);
    try {
      putProject(await call("project.set_pinned", { id: s.id, pinned: !s.pinned }));
      await refreshList();
      onChanged();
      toast(s.pinned ? "보관을 풀었어요." : "보관했어요. 정리 제안과 일괄 정리에서 빠져요.", { kind: "ok" });
    } catch (e) {
      toast(friendly(e).title, { kind: "error" });
    }
  };
  const status = !s.has_detection ? (s.has_audio ? "곡 찾기 전" : "소리 받기 전") : s.songs === 0 ? "곡 없음" : s.exported >= s.songs ? "완료" : s.exported > 0 ? `${s.exported}곡 내보냄` : s.unreviewed ? `확인 전 ${s.unreviewed}` : s.unconfirmed_mutes ? `멘트 확인 ${s.unconfirmed_mutes}` : "검수 중";
  const err = s.last_error ? friendly({ code: s.last_error.code, message: s.last_error.message }) : null;
  const remove = async () => {
    setMenu(false);
    const r = await ask({
      title: "이 작업을 삭제할까요?",
      body: [projectTitle({ source: { title: s.title } } as Project) || s.id, "받은 소리와 영상, 편집 기록이 이 PC에서 지워져요. 내보낸 파일은 그대로 남아요. 되돌릴 수 없어요."],
      icon: "warn",
      buttons: [
        { id: "cancel", label: "취소", kind: "ghost" },
        { id: "delete", label: "삭제", kind: "danger" },
      ],
    });
    if (r !== "delete") return;
    try {
      await call("project.delete", { id: s.id });
      forgetProject(s.id);
      toast("작업을 삭제했어요.", { kind: "ok" });
    } catch (e) {
      toast(friendly(e).title, { kind: "error" });
    }
  };
  return (
    <div className="proj-row" role="button" tabIndex={0} onClick={() => go({ name: "workspace", projectId: s.id, mode: "review" })} onKeyDown={(e) => e.key === "Enter" && e.target === e.currentTarget && go({ name: "workspace", projectId: s.id, mode: "review" })}>
      <Thumb url={s.thumbnail} platform={s.platform} />
      <div className="grow">
        <div className="pr-title ellipsis">
          {s.pinned && <Pin size={12} className="pr-pin" aria-label="보관함" />}
          {s.title || s.id}
        </div>
        <div className="pr-meta">
          {s.channel && <span>{s.channel}</span>}
          <span>{platformLabel(s.platform)}</span>
          {s.duration ? <span>{fmtTime(s.duration, 0, true)}</span> : null}
          <span>{s.songs}곡</span>
        </div>
      </div>
      {err && (
        <span className="tag danger" data-tip={`${KIND_LABEL[s.last_error!.kind] ?? s.last_error!.kind} 실패 · ${err.title}`} data-tip-pos="left">
          <AlertTriangle size={10} /> 실패
        </span>
      )}
      {s.vod?.status === "gone" && (
        <span className="tag doubt" data-tip="다시보기를 더 이상 열 수 없어요. 받아 둔 영상 안에서는 작업할 수 있어요." data-tip-pos="left">
          다시보기 없음
        </span>
      )}
      <span className={`tag ${status === "완료" ? "ok" : status.endsWith("전") ? "" : "accent"}`}>{status}</span>
      {usage && (
        <span className="faint mono pr-size" data-tip={`소리 ${fmtBytes(usage.audio)} · 영상 ${fmtBytes(usage.video)} · 나눈 소리 ${fmtBytes(usage.stems)}`} data-tip-pos="left">
          {fmtBytes(usage.total)}
        </span>
      )}
      <span className="faint pr-date">{fmtRelative(s.updated_at)}</span>
      <div className="pr-menu" onClick={(e) => e.stopPropagation()}>
        <button className="btn ghost icon sm" onClick={() => setMenu(!menu)} aria-label="더 보기">
          <MoreHorizontal size={16} />
        </button>
        {menu && (
          <div className="menu" onMouseLeave={() => setMenu(false)}>
            <button onClick={() => void togglePin()}>
              {s.pinned ? <PinOff size={14} /> : <Pin size={14} />} {s.pinned ? "보관 풀기" : "📌 보관하기"}
            </button>
            <button
              onClick={() => {
                setMenu(false);
                useApp.setState({ storageFocus: { ids: s.pinned ? [] : [s.id], level: null } });
                openSettings("storage");
              }}
            >
              <HardDrive size={14} /> 저장 공간 · 정리
            </button>
            {s.dir && (
              <button
                onClick={() => {
                  setMenu(false);
                  void openPath(s.dir!);
                }}
              >
                <FolderOpen size={14} /> 작업 폴더 열기
              </button>
            )}
            <button className="danger" onClick={() => void remove()}>
              <Trash2 size={14} /> 작업 삭제
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

export function Home() {
  const summaries = useProjects((s) => s.summaries);
  // disk use per project (row sizes, the cleanup card)
  const [usage, setUsage] = useState<{ byId: Map<string, StorageUsage>; free: number } | null>(null);
  const loadUsage = () => void storageAll().then((r) => r && setUsage({ byId: new Map(r.projects.map((u) => [u.project_id, u])), free: r.free }));
  const engineUp = useApp((s) => s.engine.state === "ready");
  useEffect(() => {
    if (engineUp) loadUsage();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [engineUp, summaries.length]);
  const listLoaded = useProjects((s) => s.listLoaded);
  const problems = useProjects((s) => s.problems);
  const engineReady = useApp((s) => s.engine.state === "ready");
  const queue = useJobs((s) => s.queue);
  const settings = useApp((s) => s.settings);
  const [text, setText] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<FriendlyError | null>(null);
  const [resolved, setResolved] = useState<Resolved | null>(null);
  const [multi, setMulti] = useState<string[] | null>(null);
  const [through, setThrough] = useState<"detect" | "clips">("detect");
  const [search, setSearch] = useState("");
  const [byChannel, setByChannel] = useState(false);
  const [drag, setDrag] = useState(false);
  const interrupted = useJobs((s) => s.interrupted);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const resolving = useRef(false);
  const resolve = async (input: string, force = false) => {
    setError(null);
    setResolved(null);
    setMulti(null);
    // no client-side rejection: the engine's UNRECOGNIZED_INPUT is the source of truth
    if (!input.trim() || resolving.current) return;
    resolving.current = true;
    setLoading(true);
    let again = false;
    const before = new Set(useProjects.getState().summaries.map((s) => s.id));
    try {
      const project = await call("project.create", { input: input.trim(), force });
      replaceProject(project);
      setResolved({ project, existed: before.has(project.id) });
      void refreshList();
    } catch (e) {
      if (e instanceof EngineError && e.engineCode === "LOCATION_OFFLINE") {
        const r = await ask({
          title: "이 방송의 작업이 연결되지 않은 위치에 있어요",
          body: [`${typeof e.data?.dir === "string" ? e.data.dir : "다른 드라이브"}`, "그 드라이브를 연결하면 하던 작업을 이어서 할 수 있어요. 새로 만들면 고른 곡과 멘트는 처음부터 다시 해야 해요."],
          icon: "question",
          buttons: [
            { id: "cancel", label: "취소", kind: "primary" },
            { id: "new", label: "새로 만들기", kind: "ghost" },
          ],
        });
        again = r === "new";
      }
      if (!again) setError(friendly(e));
    } finally {
      resolving.current = false;
      setLoading(false);
    }
    if (again) await resolve(input, true);
  };

  const handleText = (t: string) => {
    const inputs = extractInputs(t);
    if (inputs.length > 1) {
      setMulti(inputs);
      setResolved(null);
      setError(null);
    } else if (inputs.length === 1) void resolve(inputs[0]);
    else if (t.trim()) setError(friendly({ code: "UNRECOGNIZED_INPUT", message: t }));
  };

  const cancelCard = async () => {
    const r = resolved;
    setResolved(null);
    setText("");
    inputRef.current?.focus();
    if (r && !r.existed && !r.project.audio) {
      try {
        await call("project.delete", { id: r.project.id });
        forgetProject(r.project.id);
      } catch {
        /* ignore */
      }
    }
  };

  const openFile = async () => {
    const p = await window.cliper.pickFile({ title: "녹화 파일 열기", filters: [{ name: "녹화 파일", extensions: VIDEO_EXT }] });
    if (p) {
      setText(p);
      void resolve(p);
    }
  };

  const addQueue = async () => {
    if (!multi) return;
    try {
      await addToQueue(multi, through);
      toast(`방송 ${multi.length}개를 대기열에 넣었어요. 순서대로 ${through === "clips" ? "영상 받기" : "곡 찾기"}까지 처리해요.`, { kind: "ok", action: { label: "작업 현황", run: () => useApp.setState({ jobsOpen: true }) } });
      setMulti(null);
      setText("");
    } catch (e) {
      setError(friendly(e));
    }
  };

  const resume = async () => {
    await resumeInterrupted();
    useApp.setState({ jobsOpen: true });
  };

  // soft, non-blocking hint while typing (links.ts mirrors the engine's patterns)
  const softHint = !!text.trim() && !loading && !error && !resolved && !multi && extractInputs(text).every((x) => !inputKind(x));

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    // a just-resolved broadcast stays out of the list until it is started
    const hidden = resolved && !resolved.existed ? resolved.project.id : null;
    const list = summaries.filter((s) => s.id !== hidden);
    return q ? list.filter((s) => `${s.title ?? ""} ${s.channel ?? ""}`.toLowerCase().includes(q)) : list;
  }, [summaries, search, resolved]);
  const grouped = useMemo(() => {
    if (!byChannel) return null;
    const m = new Map<string, ProjectSummary[]>();
    for (const s of filtered) m.set(s.channel || platformLabel(s.platform) || "기타", [...(m.get(s.channel || platformLabel(s.platform) || "기타") ?? []), s]);
    return [...m.entries()];
  }, [filtered, byChannel]);

  const continueProjects = summaries
    .filter((x) => x.has_detection && x.songs > 0 && (x.unreviewed > 0 || x.unconfirmed_mutes > 0 || x.exported < x.songs || x.last_error))
    .slice(0, 2);

  return (
    <div
      className={`home${drag ? " dragging" : ""}`}
      onDragOver={(e) => {
        if (e.dataTransfer.types.includes("Files")) {
          e.preventDefault();
          setDrag(true);
        }
      }}
      onDragLeave={(e) => {
        if (e.currentTarget === e.target) setDrag(false);
      }}
      onDrop={(e) => {
        e.preventDefault();
        setDrag(false);
        const f = e.dataTransfer.files[0];
        if (!f) return;
        const more = e.dataTransfer.files.length - 1;
        if (more > 0) toast(`녹화 파일은 한 번에 하나씩 열어요. '${f.name}'만 열고 나머지 ${more}개는 넣지 않았어요.`, { kind: "warn", ttl: 8000 });
        const path = window.cliper.pathForFile(f);
        if (path) {
          setText(path);
          void resolve(path);
        }
      }}
    >
      <header className="home-top">
        <div className="brand">
          <div className="brand-mark">
            <Mic2 size={15} />
          </div>
          Cliper
        </div>
        <span className="spacer" />
        <button className="btn ghost sm" onClick={() => useApp.setState({ overlay: "help" })}>
          단축키 <kbd>?</kbd>
        </button>
        <button className="btn ghost sm" onClick={() => openSettings()}>
          <Settings2 size={15} /> 설정
        </button>
      </header>

      <div className="home-scroll">
        <div className="home-inner">
          <section className="hero">
            <h1>다시보기 링크를 붙여넣으세요</h1>
            <div className={`link-box${error ? " error" : ""}${loading ? " loading" : ""}`}>
              <input
                ref={inputRef}
                className="link-input"
                placeholder="https://chzzk.naver.com/video/1234567"
                value={text}
                spellCheck={false}
                onChange={(e) => {
                  setText(e.target.value);
                  setError(null);
                }}
                onPaste={(e) => {
                  const t = e.clipboardData.getData("text");
                  if (t) {
                    e.preventDefault();
                    setText(t.includes("\n") ? t.split(/\r?\n/).filter(Boolean).join("  ") : t.trim());
                    handleText(t);
                  }
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") handleText(text);
                  if (e.key === "Escape") setText("");
                }}
                disabled={!engineReady}
              />
              {loading ? (
                <div className="spinner" />
              ) : text ? (
                <button className="btn ghost icon sm" onClick={() => setText("")} aria-label="지우기">
                  <X size={15} />
                </button>
              ) : (
                <button
                  className="btn ghost sm"
                  onClick={async () => {
                    const t = await navigator.clipboard.readText().catch(() => "");
                    if (t) {
                      setText(t.trim());
                      handleText(t);
                    }
                  }}
                >
                  <Clipboard size={14} /> <kbd>Ctrl+V</kbd>
                </button>
              )}
            </div>
            <div className="hero-sub">
              {softHint ? (
                <span className="link-hint">
                  <Info size={13} /> 치지직·SOOP 다시보기 링크 모양이 아니에요. Enter를 누르면 그래도 확인해 볼게요.
                </span>
              ) : (
                <span>치지직 · SOOP 다시보기 링크 또는 치지직 영상 번호. 여러 개를 붙여넣으면 대기열에 넣어요.</span>
              )}
              <span className="spacer" />
              <button className="btn subtle sm" onClick={() => void openFile()} disabled={!engineReady}>
                <FolderOpen size={14} /> 녹화 파일 열기
              </button>
            </div>

            {loading && (
              <div className="bcard skeleton-card">
                <div className="thumb lg skeleton" />
                <div className="grow col">
                  <div className="skeleton" style={{ height: 16, width: "60%" }} />
                  <div className="skeleton" style={{ height: 12, width: "40%" }} />
                  <div className="faint">방송 정보를 불러오는 중…</div>
                </div>
              </div>
            )}
            {error && (
              <div className="banner error">
                <AlertTriangle size={15} />
                <div className="grow">
                  <div>{error.title}</div>
                  {error.hint && <div className="muted">{error.hint}</div>}
                  {error.detail && error.code !== "UNRECOGNIZED_INPUT" && (
                    <details>
                      <summary>자세히</summary>
                      <pre className="detail">{error.detail}</pre>
                    </details>
                  )}
                </div>
                <div className="actions">
                  {(error.action === "retry" || error.action === "cookies") && (
                    <button className="btn sm subtle" onClick={() => handleText(text)}>
                      다시 시도
                    </button>
                  )}
                  {error.action === "cookies" && (
                    <button className="btn sm subtle" onClick={() => useApp.setState({ overlay: "cookies" })}>
                      로그인 쿠키 설정 (고급)
                    </button>
                  )}
                </div>
              </div>
            )}
            {resolved && <BroadcastCard r={resolved} onCancel={() => void cancelCard()} />}
            {multi && (
              <div className="bcard multi">
                <div className="grow col">
                  <div className="bcard-title">
                    <ListPlus size={16} /> 방송 {multi.length}개를 대기열에 넣을까요?
                  </div>
                  <ol className="multi-list">
                    {multi.map((m) => (
                      <li key={m} className="ellipsis mono">
                        {m}
                      </li>
                    ))}
                  </ol>
                  <div className="row">
                    <span className="label">어디까지</span>
                    <div className="seg">
                      <button className={through === "detect" ? "on" : ""} onClick={() => setThrough("detect")}>
                        곡 찾기까지
                      </button>
                      <button className={through === "clips" ? "on" : ""} onClick={() => setThrough("clips")}>
                        영상 받기와 멘트 제안까지
                      </button>
                    </div>
                  </div>
                  <div className="hint">순서대로 하나씩 처리해요. 밤새 돌려 두고 아침에 확인하세요. 처리 중에는 PC가 절전 모드로 들어가지 않아요.</div>
                </div>
                <div className="bcard-actions">
                  <button className="btn ghost" onClick={() => setMulti(null)}>
                    취소
                  </button>
                  <button className="btn primary lg" onClick={() => void addQueue()}>
                    대기열에 넣기
                  </button>
                </div>
              </div>
            )}
          </section>

          {interrupted.length > 0 && (
            <div className="banner warn">
              <History size={15} />
              <span className="grow">지난번에 멈춘 작업 {interrupted.length}개가 있어요. 다 받은 영상과 내보낸 곡은 건너뛰고 이어서 해요(소리 받기는 처음부터 다시 받아요).</span>
              <div className="actions">
                <button className="btn sm ghost" onClick={() => hideInterrupted()}>
                  나중에
                </button>
                <button className="btn sm primary" onClick={() => void resume()}>
                  이어서 하기
                </button>
              </div>
            </div>
          )}

          {problems && problems.broken.length + problems.offline.length > 0 && (
            <div className="banner warn">
              <AlertTriangle size={15} />
              <div className="grow col">
                {problems.broken.map((b) => (
                  <div key={b.dir} className="row">
                    <span className="grow">
                      '{b.name}' 작업을 열 수 없어요. {b.code === "SCHEMA_NEWER" ? "더 새 버전의 Cliper에서 저장했어요. 앱을 업데이트해 주세요." : "작업 파일이 손상됐거나 읽을 수 없어요. 폴더의 파일은 그대로 있어요."}
                    </span>
                    <button className="btn xs subtle" onClick={() => void openPath(b.dir)}>
                      <FolderOpen size={12} /> 폴더 열기
                    </button>
                  </div>
                ))}
                {problems.offline.map((d) => (
                  <div key={d}>연결되지 않은 위치라 작업을 보여 줄 수 없어요: {d}</div>
                ))}
              </div>
            </div>
          )}

          {usage && <CleanupCard summaries={summaries} usage={usage} />}

          {continueProjects.length > 0 && (
            <section className="home-section">
              <div className="section-title">이어서 할 작업</div>
              {continueProjects.map((x) => (
                <ContinueCard key={x.id} s={x} />
              ))}
            </section>
          )}

          {queue.length > 0 && (
            <section className="home-section">
              <div className="section-title">
                <Layers size={14} /> 여러 방송 대기열
              </div>
              <div className="queue-list">
                {queue.map((q) => (
                  <div key={q.id} className="queue-row">
                    <span className={`tag ${q.status === "done" ? "ok" : q.status === "failed" ? "danger" : q.status === "running" ? "accent" : ""}`}>
                      {{ waiting: "대기", running: "처리 중", done: "완료", failed: "실패", cancelled: "취소" }[q.status]}
                    </span>
                    <span className="grow ellipsis">{(q.project_id && summaries.find((s) => s.id === q.project_id)?.title) || q.input}</span>
                    {q.status === "failed" && <span className="faint ellipsis" style={{ maxWidth: 260 }}>{friendly(q.error).title}</span>}
                    {(q.status === "done" || q.status === "failed") && q.project_id && summaries.some((s) => s.id === q.project_id && s.has_detection) && (
                      <button className="btn xs subtle" onClick={() => go({ name: "workspace", projectId: q.project_id!, mode: "review" })}>
                        검수하기
                      </button>
                    )}
                  </div>
                ))}
              </div>
            </section>
          )}

          <section className="home-section">
            <div className="section-title">
              최근 작업
              <button className="btn xs ghost" onClick={() => void openOtherProject()} disabled={!engineReady} data-tip={"탐색기에서 옮긴 작업 폴더나 다른 드라이브의 작업을 목록에 넣어요\nproject.json이 있는 작업 폴더를 고르세요"} data-tip-pos="left">
                <FolderOpen size={13} /> 다른 위치의 작업 열기
              </button>
            </div>
            {(filtered.length > 0 || search) && (
              <div className="row list-tools">
                <div className="search">
                  <Search size={14} />
                  <input className="input sm" placeholder="방송 제목, 채널 검색" value={search} onChange={(e) => setSearch(e.target.value)} />
                </div>
                <button className={`btn sm ${byChannel ? "active" : "ghost"}`} onClick={() => setByChannel(!byChannel)}>
                  <Users size={14} /> 채널별
                </button>
              </div>
            )}
            {!listLoaded && engineReady && <div className="skeleton" style={{ height: 56 }} />}
            {listLoaded && filtered.length === 0 && !search && (
              <div className="empty-home">
                <p>아직 작업한 방송이 없어요. 위에 링크를 붙여넣으면 시작돼요.</p>
                <div className="steps3">
                  <span>
                    <b>1</b> 링크 붙여넣기
                  </span>
                  <ArrowRight size={14} />
                  <span>
                    <b>2</b> 곡 확인
                  </span>
                  <ArrowRight size={14} />
                  <span>
                    <b>3</b> 내보내기
                  </span>
                </div>
              </div>
            )}
            {grouped
              ? grouped.map(([ch, list]) => (
                  <div key={ch} className="channel-group">
                    <div className="channel-name">
                      {ch} <span className="faint">{list.length}</span>
                    </div>
                    {list.map((s) => (
                      <ProjectRow key={s.id} s={s} usage={usage?.byId.get(s.id)} onChanged={loadUsage} />
                    ))}
                  </div>
                ))
              : filtered.map((s) => <ProjectRow key={s.id} s={s} usage={usage?.byId.get(s.id)} onChanged={loadUsage} />)}
          </section>
          <div className="home-foot faint">
            <Play size={12} /> 처음이라면 <kbd>?</kbd>로 단축키를 확인해 보세요 · 기본 화질 {settings.videoHeight ? `${settings.videoHeight}p` : "최고"} · 앞뒤 여유 {settings.marginSec}초
          </div>
        </div>
      </div>
      {drag && (
        <div className="drop-overlay">
          <Film size={32} />
          <div>녹화 파일을 놓으면 새 작업을 만들어요</div>
          <div className="faint">원본 파일은 바뀌지 않아요</div>
        </div>
      )}
    </div>
  );
}


const DAY = 86400 * 1000;

/**
 * 정리 제안 카드 (14.9, Q-S5): drive under 20 GB free, or unpinned projects untouched for 14+ days
 * holding over 10 GB of video. Only suggests: [살펴보기] opens 저장 공간 with them selected.
 * [다음에] hides it for 7 days. Projects whose replay is gone are never preselected.
 */
function CleanupCard({ summaries, usage }: { summaries: ProjectSummary[]; usage: { byId: Map<string, StorageUsage>; free: number } }) {
  const [snoozed, setSnoozed] = useState<boolean | null>(null);
  useEffect(() => {
    void window.cliper.getState<number>("cleanupSnoozeUntil").then((t) => setSnoozed(!!t && t > Date.now()));
  }, []);
  if (snoozed !== false) return null;
  const old = summaries.filter((s) => {
    const u = usage.byId.get(s.id);
    return u && !u.pinned && s.vod?.status !== "gone" && Date.now() - new Date(u.updated_at).getTime() > 14 * DAY && u.video + u.stems > 0;
  });
  const oldBytes = old.reduce((n, s) => n + (usage.byId.get(s.id)!.video + usage.byId.get(s.id)!.stems), 0);
  const lowDisk = usage.free < 20e9;
  if (!(oldBytes > 10e9 || (lowDisk && old.length > 0))) return null;
  return (
    <div className="banner info cleanup-card">
      <HardDrive size={15} />
      <span className="grow">
        {lowDisk ? `작업 폴더 드라이브의 남은 공간이 ${fmtBytes(usage.free)}예요. ` : ""}
        2주 넘게 손대지 않은 작업 {old.length}개가 영상 {fmtBytes(oldBytes)}를 쓰고 있어요. 곡 목록과 경계, 멘트 구간은 정리해도 남아요.
      </span>
      <div className="actions">
        <button
          className="btn sm ghost"
          onClick={() => {
            void window.cliper.setState("cleanupSnoozeUntil", Date.now() + 7 * DAY);
            setSnoozed(true);
          }}
        >
          다음에
        </button>
        <button
          className="btn sm subtle"
          onClick={() => {
            useApp.setState({ storageFocus: { ids: old.map((s) => s.id), level: "video" } });
            openSettings("storage");
          }}
        >
          살펴보기
        </button>
      </div>
    </div>
  );
}
