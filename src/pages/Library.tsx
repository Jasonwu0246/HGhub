import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api } from "../api";
import type { VideoCard } from "../types";
import { useStore } from "../store";
import { Empty, Img } from "../components/ui";
import { IFilm, IShuffle } from "../icons";

/* 网页版「剧库」：全部剧的封面墙。每次打开随机打乱顺序，「换一批」重新洗牌。
   点封面 → 从这部剧开始进入刷剧流（顺序就是封面墙的顺序），画面上可点「看全集」逐集刷。 */

type Lite = Pick<VideoCard, "id" | "title" | "cover" | "episode_count" | "total_episodes" | "is_finished">;

const CACHE_KEY = "hg_library_v1";
const CACHE_TTL = 6 * 60 * 60 * 1000;
const PAGE_SIZE = 30;
const CONCURRENCY = 3;

function shuffle<T>(arr: T[]): T[] {
  const a = arr.slice();
  for (let i = a.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [a[i], a[j]] = [a[j], a[i]];
  }
  return a;
}

const lite = (v: VideoCard): Lite => ({
  id: v.id, title: v.title, cover: v.cover,
  episode_count: v.episode_count, total_episodes: v.total_episodes, is_finished: v.is_finished,
});

function readCache(): { at: number; items: Lite[] } | null {
  try {
    const raw = localStorage.getItem(CACHE_KEY);
    if (!raw) return null;
    const c = JSON.parse(raw);
    return Array.isArray(c?.items) && typeof c?.at === "number" ? c : null;
  } catch {
    return null;
  }
}
function writeCache(items: Lite[]) {
  try { localStorage.setItem(CACHE_KEY, JSON.stringify({ at: Date.now(), items })); } catch { /* 空间不足 / 无痕模式 */ }
}

export default function Library({ active }: { active: boolean }) {
  const { push, lineVersion } = useStore();
  const [items, setItems] = useState<Lite[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  /** 有几页没拉到：不写缓存，提示用户点「刷新」重试 */
  const [missing, setMissing] = useState(0);
  const scrollRef = useRef<HTMLDivElement>(null);
  const started = useRef(false);
  const runId = useRef(0);

  /** 拉全部页：先拿第 1 页得到总页数，其余页并发拉取；边到边追加（新到的这批先打乱再接在后面） */
  const loadAll = useCallback(async () => {
    const my = ++runId.current;
    setLoading(true);
    setError("");
    setMissing(0);
    let failed = 0;
    const seen = new Set<number>();
    const all: Lite[] = [];
    const add = (list: VideoCard[]) => {
      const fresh = list.filter((v) => v && !seen.has(v.id)).map(lite);
      fresh.forEach((v) => seen.add(v.id));
      all.push(...fresh);
      if (my === runId.current) setItems((prev) => [...prev, ...shuffle(fresh)]);
    };
    try {
      setItems([]);
      const first = await api.feed(1, PAGE_SIZE);
      if (my !== runId.current) return;
      const pages = Math.max(1, first?.pagination?.pages || 1);
      setTotal(first?.pagination?.total || 0);
      add(first?.items || []);
      let next = 2;
      const worker = async () => {
        while (next <= pages && my === runId.current) {
          const p = next++;
          try {
            const r = await api.feed(p, PAGE_SIZE);
            add(r?.items || []);
          } catch {
            failed++; /* 单页失败不影响其它页；整份列表不进缓存，下次打开会重新拉 */
          }
        }
      };
      await Promise.all(Array.from({ length: CONCURRENCY }, worker));
      if (my !== runId.current) return;
      // 只有全部页都拉到才缓存，否则缺的剧会在缓存有效期内一直缺
      if (all.length && !failed) writeCache(all);
      setMissing(failed);
      // 边到边追加时前面总是第 1 页的剧；全部到齐后，若用户还没往下翻就整体重新洗牌
      if ((scrollRef.current?.scrollTop ?? 0) < 40) setItems(shuffle(all));
      else setItems((prev) => (prev.length === all.length ? prev : [...prev, ...shuffle(all.filter((v) => !prev.some((p) => p.id === v.id)))]));
    } catch (e) {
      if (my === runId.current) setError((e as Error).message || "加载失败");
    } finally {
      if (my === runId.current) setLoading(false);
    }
  }, []);

  /* 首次进入：缓存新鲜就直接用（打乱），否则拉全量 */
  useEffect(() => {
    if (!active || started.current) return;
    started.current = true;
    const c = readCache();
    if (c && c.items.length && Date.now() - c.at < CACHE_TTL) {
      setItems(shuffle(c.items));
      setTotal(c.items.length);
    } else {
      void loadAll();
    }
  }, [active, loadAll]);

  /* 切换线路后重拉 */
  useEffect(() => {
    if (lineVersion === 0) return;
    try { localStorage.removeItem(CACHE_KEY); } catch { /* 忽略 */ }
    started.current = false;
    setItems([]);
    if (active) { started.current = true; void loadAll(); }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [lineVersion]);

  const reshuffle = () => {
    setItems((prev) => shuffle(prev));
    scrollRef.current?.scrollTo({ top: 0, behavior: "smooth" });
  };

  const ids = useMemo(() => items.map((v) => v.id), [items]);
  const open = (i: number) => push({ kind: "feed", videoIds: ids, index: i, title: "剧库", source: "library" });

  return (
    <div data-page="library" className="absolute inset-0 bg-bg flex flex-col">
      <div className="shrink-0 px-4 pb-2 flex items-center gap-2" style={{ paddingTop: "calc(var(--sat, 0px) + 14px)" }}>
        <div className="min-w-0">
          <div className="text-[20px] font-bold text-on leading-tight">剧库</div>
          <div className="text-[11px] text-mut mt-0.5">
            {loading ? `加载中… ${items.length}${total ? ` / ${total}` : ""}`
              : missing ? `共 ${items.length} 部 · 有 ${missing} 页没加载到，点「刷新」重试`
              : `共 ${items.length} 部 · 随机排列`}
          </div>
        </div>
        <button onClick={reshuffle} disabled={!items.length}
          className="ml-auto h-8 px-3 rounded-full bg-s3 text-on text-[12px] font-semibold flex items-center gap-1.5 disabled:opacity-40 pressable">
          <IShuffle size={14} /> 换一批
        </button>
        <button onClick={() => { try { localStorage.removeItem(CACHE_KEY); } catch { /* 忽略 */ } void loadAll(); }}
          disabled={loading} title="重新拉取剧目列表"
          className="h-8 px-3 rounded-full bg-s3 text-mut text-[12px] font-semibold disabled:opacity-40 pressable">
          刷新
        </button>
      </div>

      <div ref={scrollRef} className="flex-1 scroll-y px-3" style={{ paddingBottom: "calc(var(--sab, 0px) + 64px)" }}>
        {items.length ? (
          <div className="grid gap-x-2.5 gap-y-3" style={{ gridTemplateColumns: "repeat(auto-fill, minmax(104px, 1fr))" }}>
            {items.map((v, i) => {
              const eps = v.total_episodes || v.episode_count || 0;
              return (
                <button key={v.id} onClick={() => open(i)} className="text-left pressable min-w-0">
                  <div className="relative w-full rounded-(--r-sm) overflow-hidden bg-s3" style={{ aspectRatio: "3 / 4" }}>
                    <Img src={v.cover} alt={v.title} eager={i < 12} />
                    {eps > 0 && (
                      <span className="absolute right-1 bottom-1 px-1.5 py-0.5 rounded-md text-[10px] font-semibold text-white"
                        style={{ background: "rgba(0,0,0,.55)" }}>
                        {v.is_finished ? `全${eps}集` : `${eps}集`}
                      </span>
                    )}
                  </div>
                  <div className="mt-1.5 text-[12px] leading-snug text-on line-clamp-2">{v.title}</div>
                </button>
              );
            })}
          </div>
        ) : !loading && error ? (
          <div className="h-full flex items-center justify-center">
            <Empty icon={<IFilm size={26} />} title="剧库加载失败" sub={error} action="重试" onAction={() => void loadAll()} />
          </div>
        ) : !loading ? (
          <div className="h-full flex items-center justify-center"><Empty icon={<IFilm size={26} />} title="暂无剧目" /></div>
        ) : (
          <div className="h-full flex items-center justify-center"><div className="w-9 h-9 spinner" /></div>
        )}
      </div>
    </div>
  );
}
