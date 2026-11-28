import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import DOMPurify from "dompurify";
import { marked } from "marked";
import { Check, Download, ExternalLink, Heart, Package, Search, WifiOff } from "lucide-react";
import { api, errorOf, type ContentKind, type Instance, type Json, type ProjectType, type SearchHit } from "../lib/api";
import { ago, compact, date } from "../lib/format";
import { errText, getLang, t, type Key } from "../lib/i18n";
import { fail, getState, navigate, setState, toast, useStore } from "../lib/store";
import { Empty, InstanceIcon, LoaderBadge, Modal, pressable, Seg, Select } from "../components/ui";

const TYPES: ProjectType[] = ["mod", "modpack", "resourcepack", "shader"];

const CATEGORIES: Record<ProjectType, string[]> = {
  mod: ["optimization", "utility", "decoration", "adventure", "worldgen", "technology", "magic", "storage", "mobs", "equipment", "food", "library", "social", "transportation", "game-mechanics", "management"],
  modpack: ["adventure", "kitchen-sink", "lightweight", "optimization", "technology", "magic", "quests", "multiplayer", "combat", "challenging"],
  resourcepack: ["vanilla-like", "realistic", "simplistic", "themed", "cartoon", "16x", "32x", "64x", "128x", "gui", "fonts", "audio"],
  shader: ["vanilla-like", "realistic", "semi-realistic", "fantasy", "cartoon", "potato", "low", "medium", "high", "path-tracing", "pbr"],
};

const CAT_UK: Record<string, string> = {
  optimization: "Оптимізація",
  utility: "Утиліти",
  decoration: "Декор",
  adventure: "Пригоди",
  worldgen: "Генерація світу",
  technology: "Технології",
  magic: "Магія",
  storage: "Сховища",
  mobs: "Моби",
  equipment: "Спорядження",
  food: "Їжа",
  library: "Бібліотеки",
  social: "Спілкування",
  transportation: "Транспорт",
  "game-mechanics": "Механіки",
  management: "Керування",
  "kitchen-sink": "Усе й одразу",
  lightweight: "Легкі",
  quests: "Квести",
  multiplayer: "Мультиплеєр",
  combat: "Бої",
  challenging: "Складні",
  "vanilla-like": "Як ванільні",
  realistic: "Реалістичні",
  simplistic: "Прості",
  themed: "Тематичні",
  cartoon: "Мультяшні",
  gui: "Інтерфейс",
  fonts: "Шрифти",
  audio: "Звуки",
  "semi-realistic": "Напівреалістичні",
  fantasy: "Фентезі",
  potato: "Для слабких ПК",
  low: "Легкі",
  medium: "Середні",
  high: "Вимогливі",
  "path-tracing": "Трасування",
  pbr: "PBR",
};

const BRANDS: Record<string, string> = { fabric: "Fabric", forge: "Forge", neoforge: "NeoForge", quilt: "Quilt", babric: "Babric", iris: "Iris", optifine: "OptiFine", canvas: "Canvas", vanilla: "Vanilla", minecraft: "Minecraft" };

function catName(c: string) {
  if (BRANDS[c]) return BRANDS[c];
  // Тег без перекладу (bukkit, cursed) хоча б з великої літери, а не сирим ідентифікатором.
  return (getLang() === "uk" && CAT_UK[c]) || c.replace(/-/g, " ").replace(/^./, (x) => x.toUpperCase());
}

const KIND: Record<string, ContentKind> = { mod: "mods", resourcepack: "resourcepacks", shader: "shaderpacks" };

function useDebounced<T>(value: T, ms: number): T {
  const [v, setV] = useState(value);
  useEffect(() => {
    const id = setTimeout(() => setV(value), ms);
    return () => clearTimeout(id);
  }, [value, ms]);
  return v;
}

export function Browse({ type: initialType, instanceId }: { type?: ProjectType; instanceId?: string | null }) {
  const instances = useStore((s) => s.instances);
  const lastInstance = useStore((s) => s.settings?.lastInstance);
  const [type, setType] = useState<ProjectType>(initialType ?? "mod");
  // Без явного вибору — остання збірка: тоді «Встановити» працює одразу.
  const [target, setTarget] = useState<string | null>(instanceId ?? (instances.find((i) => i.id === lastInstance) ?? instances[0])?.id ?? null);
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState("relevance");
  const [cats, setCats] = useState<string[]>([]);
  const [hits, setHits] = useState<SearchHit[] | null>(null);
  const [total, setTotal] = useState(0);
  const [offline, setOffline] = useState(false);
  const [retryKey, setRetryKey] = useState(0);
  const [loadingMore, setLoadingMore] = useState(false);
  const [open, setOpen] = useState<SearchHit | null>(null);
  const [installed, setInstalled] = useState<Set<string>>(new Set());
  const installing = useStore((s) => s.installing);
  const q = useDebounced(query, 300);
  const reqId = useRef(0);

  const inst = instances.find((i) => i.id === target) ?? null;
  const useTarget = type !== "modpack" && inst;

  useEffect(() => {
    if (initialType) setType(initialType);
    if (instanceId) setTarget(instanceId);
  }, [initialType, instanceId]);

  // Новий порожній масив щоразу перезапустив би пошук удруге.
  useEffect(() => setCats((c) => (c.length ? [] : c)), [type]);

  // Від збірки беремо лише версію й модлоадер, бо об'єкт збірки оновлюється з кожним instances-changed
  // (запуск чи вихід із гри), і пошук скидався б на початок.
  const gameVersion = useTarget ? inst!.mcVersion : null;
  const loader = useTarget && type === "mod" ? inst!.loader : null;
  const params = useMemo(
    () => ({ query: q, projectType: type, gameVersion, loader, categories: cats, sort, limit: 20 }),
    [q, type, gameVersion, loader, cats, sort],
  );

  useEffect(() => {
    const id = ++reqId.current;
    setHits(null);
    api
      .search({ ...params, offset: 0 })
      .then((r) => {
        if (id !== reqId.current) return;
        setHits(r.hits);
        setTotal(r.total_hits);
        setOffline(false);
      })
      .catch(() => {
        if (id !== reqId.current) return;
        setHits([]);
        setOffline(true);
      });
  }, [params, retryKey]);

  const installedReq = useRef(0);
  const refreshInstalled = useCallback(() => {
    // Відповідь для попередньої збірки чи типу не має перезаписати свіжішу.
    const id = ++installedReq.current;
    if (!useTarget) return setInstalled(new Set());
    api
      .content(inst!.id, KIND[type])
      .then((items) => id === installedReq.current && setInstalled(new Set(items.map((i) => i.projectId).filter(Boolean) as string[])))
      .catch(() => id === installedReq.current && setInstalled(new Set()));
  }, [useTarget, inst, type]);

  // Що встановлюється в обрану збірку (чи як модпак) — навіть якщо почали до переходу на іншу сторінку.
  const scope = type === "modpack" ? "modpack" : (inst?.id ?? "");
  const busy = useMemo(() => new Set(Object.keys(installing).filter((k) => k.startsWith(`${scope}:`)).map((k) => k.slice(scope.length + 1))), [installing, scope]);
  const busyKey = [...busy].join();

  // Після кожного завершеного встановлення (зокрема розпочатого на попередньому відкритті сторінки).
  useEffect(() => refreshInstalled(), [refreshInstalled, busyKey]);

  const more = async () => {
    if (!hits) return;
    const id = reqId.current;
    setLoadingMore(true);
    try {
      const r = await api.search({ ...params, offset: hits.length });
      // Поки вантажилось, змінили запит чи фільтри, і ці результати вже не до речі.
      if (id === reqId.current) setHits([...hits, ...r.hits]);
    } catch (e) {
      fail(e);
    } finally {
      setLoadingMore(false);
    }
  };

  const install = async (hit: SearchHit, versionId?: string) => {
    const key = `${scope}:${hit.project_id}`;
    if (getState().installing[key]) return;
    setState((s) => ({ installing: { ...s.installing, [key]: true } }));
    try {
      if (type === "modpack") {
        let vid = versionId;
        if (!vid) {
          const versions = await api.projectVersions(hit.project_id, [], []);
          vid = (versions.find((v: Json) => v.version_type === "release") ?? versions[0])?.id;
        }
        if (!vid) throw { code: "no_compatible_version", message: "" };
        const created = await api.installModpack(vid, hit.title);
        toast("success", t("browse.modpack_done", { name: created.name }));
        navigate({ page: "instance", id: created.id });
      } else if (inst) {
        const res = await api.install(inst.id, hit.project_id, versionId);
        toast("success", t("browse.installed_toast", { names: res.map((r) => r.title).join(", ") }));
      }
    } catch (e) {
      fail(e);
    } finally {
      setState((s) => {
        const { [key]: _, ...rest } = s.installing;
        return { installing: rest };
      });
    }
  };

  const instanceOptions = [
    { value: "", label: t("browse.no_instance") },
    ...instances.map((i) => ({ value: i.id, label: i.name, sub: `${i.mcVersion} · ${i.loader}`, search: i.name, icon: <InstanceIcon inst={i} size={20} /> })),
  ];

  return (
    <div className="page browse">
      <div className="page-head">
        <div className="grow">
          <h1>{t("browse.title")}</h1>
          <p className="muted" style={{ marginTop: 4 }}>
            {t("browse.subtitle")}
          </p>
        </div>
        {type !== "modpack" && (
          <div className="field" style={{ width: 280 }}>
            <label>{t("browse.for")}</label>
            <Select value={target ?? ""} options={instanceOptions} onChange={(v) => setTarget(v || null)} searchable={instances.length > 8} />
          </div>
        )}
      </div>

      <div className="browse-bar">
        <Seg<ProjectType> value={type} onChange={setType} options={TYPES.map((x) => ({ value: x, label: t(`browse.type.${x}` as Key) }))} />
        <div className="input-wrap grow">
          <Search size={16} />
          <input className="input" placeholder={t("browse.search_ph")} value={query} onChange={(e) => setQuery(e.target.value)} />
        </div>
        <Select
          value={sort}
          minWidth={210}
          className="sort"
          onChange={setSort}
          options={["relevance", "downloads", "follows", "newest", "updated"].map((s) => ({ value: s, label: t(`browse.sort.${s}` as Key) }))}
        />
      </div>

      <div className="chips">
        {CATEGORIES[type].map((c) => (
          <button key={c} className={`chip ${cats.includes(c) ? "on" : ""}`} aria-pressed={cats.includes(c)} onClick={() => setCats((cur) => (cur.includes(c) ? cur.filter((x) => x !== c) : [...cur, c]))}>
            {catName(c)}
          </button>
        ))}
      </div>

      {type !== "modpack" && !inst && <div className="hint-bar">{t("browse.no_instance_hint")}</div>}
      {type === "mod" && inst?.loader === "vanilla" && <div className="hint-bar warn">{t("browse.vanilla_mods")}</div>}

      {hits === null ? (
        <div className="results" aria-busy="true">
          {[0, 1, 2, 3, 4].map((i) => (
            <div key={i} className="skeleton" style={{ height: 96 }} aria-hidden="true" />
          ))}
        </div>
      ) : offline ? (
        <Empty icon={<WifiOff size={36} className="faint" />} title={t("browse.load_failed")}>
          <button className="btn" onClick={() => setRetryKey((k) => k + 1)}>
            {t("common.retry")}
          </button>
        </Empty>
      ) : hits.length === 0 ? (
        <Empty icon={<Search size={36} className="faint" />} title={t("browse.nothing")} text={t("browse.nothing_text")}>
          {(query || cats.length > 0 || sort !== "relevance") && (
            <button
              className="btn"
              onClick={() => {
                setQuery("");
                setCats([]);
                setSort("relevance");
              }}
            >
              {t("common.reset_filters")}
            </button>
          )}
        </Empty>
      ) : (
        <>
          <p className="faint" style={{ fontSize: 12.5, margin: "4px 2px 10px" }}>
            {t("browse.results", { n: compact(total) })}
          </p>
          <div className="results">
            {hits.map((h) => {
              const isInstalled = installed.has(h.project_id);
              const isBusy = busy.has(h.project_id);
              const canInstall = type === "modpack" || (!!inst && !(type === "mod" && inst.loader === "vanilla"));
              return (
                <div key={h.project_id} className="result" aria-label={h.title} {...pressable(() => setOpen(h))}>
                  <div className="result-icon">{h.icon_url ? <img src={h.icon_url} alt="" loading="lazy" /> : <Package size={26} className="faint" />}</div>
                  <div className="grow" style={{ minWidth: 0 }}>
                    <div className="row" style={{ gap: 8 }}>
                      <b className="ellipsis">{h.title}</b>
                      <span className="faint ellipsis" style={{ fontSize: 12.5 }}>
                        {t("browse.by", { author: h.author })}
                      </span>
                    </div>
                    <p className="muted desc">{h.description}</p>
                    <div className="result-meta">
                      <span>
                        <Download size={13} />
                        {compact(h.downloads)}
                      </span>
                      <span>{t("browse.updated", { when: ago(new Date(h.date_modified).getTime()) })}</span>
                      {/* Повний список тегів у деталях проєкту; тут лише те, що вирішує, чи підійде. */}
                      {(type === "mod" ? (inst && h.categories.includes(inst.loader) ? [inst.loader] : []) : h.categories.filter((c) => BRANDS[c]).slice(0, 2)).map((c) => (
                        <span key={c} className="tag">
                          {catName(c)}
                        </span>
                      ))}
                    </div>
                  </div>
                  <div onClick={(e) => e.stopPropagation()}>
                    {isInstalled ? (
                      <span className="installed-mark">
                        <Check size={14} />
                        {t("common.installed")}
                      </span>
                    ) : (
                      <button className={`btn sm ${type === "modpack" ? "blue" : "primary"}`} disabled={!canInstall || isBusy} onClick={() => install(h)}>
                        {isBusy ? <div className="spinner" style={{ width: 13, height: 13 }} /> : <Download size={14} />}
                        {type === "modpack" ? t("browse.install_modpack") : t("common.install")}
                      </button>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
          {hits.length < total && (
            <div className="row" style={{ justifyContent: "center", marginTop: 16 }}>
              <button className="btn" onClick={more} disabled={loadingMore}>
                {loadingMore && <div className="spinner" style={{ width: 14, height: 14 }} />}
                {t("browse.load_more")}
              </button>
            </div>
          )}
        </>
      )}
      {open && (
        <ProjectModal
          hit={open}
          type={type}
          inst={useTarget ? inst : null}
          installed={installed.has(open.project_id)}
          busy={busy.has(open.project_id)}
          onInstall={(vid) => install(open, vid)}
          onClose={() => setOpen(null)}
        />
      )}
    </div>
  );
}

function ProjectModal(props: { hit: SearchHit; type: ProjectType; inst: Instance | null; installed: boolean; busy: boolean; onInstall: (versionId?: string) => void; onClose: () => void }) {
  const { hit, inst, type } = props;
  const [project, setProject] = useState<Json | null>(null);
  const [projectError, setProjectError] = useState<string | null>(null);
  const [versions, setVersions] = useState<Json[] | null>(null);
  const [tab, setTab] = useState<"desc" | "versions">("desc");
  const [shot, setShot] = useState(0);
  const [chan, setChan] = useState<"all" | "release" | "beta" | "alpha">("all");
  const [gv, setGv] = useState("");
  const [ld, setLd] = useState("");
  const [limit, setLimit] = useState(50);

  // Від полів, а не від об'єкта збірки: він оновлюється після кожного встановлення, і запити повторювались би.
  const instLoader = inst?.loader;
  const instMc = inst?.mcVersion;
  useEffect(() => {
    setProjectError(null);
    api
      .project(hit.project_id)
      .then(setProject)
      .catch((e) => setProjectError(errText(errorOf(e))));
    const loaders = instLoader && type === "mod" ? (instLoader === "quilt" ? ["quilt", "fabric"] : [instLoader]) : [];
    const games = instMc ? [instMc] : [];
    api
      .projectVersions(hit.project_id, loaders, games)
      .then(setVersions)
      .catch(() => setVersions([]));
  }, [hit.project_id, inst?.id, instMc, instLoader, type]); // eslint-disable-line react-hooks/exhaustive-deps

  const body = useMemo(() => {
    if (!project?.body) return "";
    const html = marked.parse(project.body as string, { async: false }) as string;
    return DOMPurify.sanitize(html, { FORBID_TAGS: ["style", "iframe", "form", "script"], FORBID_ATTR: ["style"] });
  }, [project]);

  const [gameVersions, loaderList, channels] = useMemo(() => {
    const g = new Set<string>();
    const l = new Set<string>();
    const c = new Set<string>();
    for (const v of versions ?? []) {
      (v.game_versions as string[]).forEach((x) => g.add(x));
      (v.loaders as string[]).forEach((x) => l.add(x));
      c.add(v.version_type);
    }
    // Спершу релізи гри від найновішого, снапшоти в кінці.
    const rel = (x: string) => /^\d+(\.\d+)+$/.test(x);
    const sorted = [...g].sort((a, b) => Number(rel(b)) - Number(rel(a)) || b.localeCompare(a, undefined, { numeric: true }));
    return [sorted, [...l], (["release", "beta", "alpha"] as const).filter((x) => c.has(x))];
  }, [versions]);
  const shown = (versions ?? []).filter(
    (v) => (chan === "all" || v.version_type === chan) && (!gv || (v.game_versions as string[]).includes(gv)) && (!ld || (v.loaders as string[]).includes(ld)),
  );

  const gallery: string[] = (project?.gallery ?? []).map((g: Json) => g.url as string);
  const links: [string, string | undefined][] = [
    ["Modrinth", `https://modrinth.com/${project?.project_type ?? "project"}/${hit.slug}`],
    [t("browse.source"), project?.source_url],
    ["Wiki", project?.wiki_url],
    ["Discord", project?.discord_url],
  ];
  const canInstall = type === "modpack" || (!!inst && !(type === "mod" && inst.loader === "vanilla"));

  return (
    <Modal onClose={props.onClose} size="xwide">
      <div className="proj-head">
        <div className="result-icon lg">{hit.icon_url ? <img src={hit.icon_url} alt="" /> : <Package size={34} className="faint" />}</div>
        <div className="grow" style={{ minWidth: 0 }}>
          <h2>{hit.title}</h2>
          <p className="muted">{hit.description}</p>
          <div className="result-meta" style={{ marginTop: 8 }}>
            <span>{t("browse.by", { author: hit.author })}</span>
            <span>
              <Download size={13} />
              {compact(hit.downloads)} {t("browse.downloads")}
            </span>
            <span>
              <Heart size={13} />
              {compact(hit.follows)}
            </span>
            {(hit.display_categories ?? hit.categories).map((c) => (
              <span key={c} className="tag">
                {catName(c)}
              </span>
            ))}
          </div>
        </div>
        <div className="proj-actions">
          {props.installed ? (
            <span className="installed-mark">
              <Check size={15} />
              {t("common.installed")}
            </span>
          ) : (
            <button className={`btn ${type === "modpack" ? "blue" : "primary"}`} disabled={!canInstall || props.busy} onClick={() => props.onInstall()}>
              {props.busy ? <div className="spinner" style={{ width: 14, height: 14 }} /> : <Download size={15} />}
              {type === "modpack" ? t("browse.install_modpack") : t("common.install")}
            </button>
          )}
          {inst && (
            <span className="faint row" style={{ gap: 6, fontSize: 12 }}>
              <InstanceIcon inst={inst} size={16} />
              {inst.name}
            </span>
          )}
        </div>
      </div>

      {gallery.length > 0 && (
        <div className="gallery">
          <img src={gallery[shot]} alt="" />
          {gallery.length > 1 && (
            <div className="gallery-thumbs">
              {gallery.slice(0, 10).map((g, i) => (
                <button key={g} className={i === shot ? "on" : ""} onClick={() => setShot(i)}>
                  <img src={g} alt="" loading="lazy" />
                </button>
              ))}
            </div>
          )}
        </div>
      )}

      <nav className="tabs" style={{ marginBottom: 0 }}>
        <button className={`tab ${tab === "desc" ? "on" : ""}`} onClick={() => setTab("desc")}>
          {t("browse.description")}
        </button>
        <button className={`tab ${tab === "versions" ? "on" : ""}`} onClick={() => setTab("versions")}>
          {t("browse.versions")}
          {versions && <span className="count">{versions.length}</span>}
        </button>
        <div className="grow" />
        {links
          .filter(([, u]) => u)
          .map(([name, u]) => (
            <button key={name} className="btn ghost sm" onClick={() => api.openUrl(u!).catch(fail)}>
              {name}
              <ExternalLink size={12} />
            </button>
          ))}
      </nav>

      {tab === "desc" ? (
        project ? (
          <div
            className="prose selectable"
            dangerouslySetInnerHTML={{ __html: body }}
            onClick={(e) => {
              const a = (e.target as HTMLElement).closest("a");
              if (a?.href) {
                e.preventDefault();
                api.openUrl(a.href).catch(fail);
              }
            }}
          />
        ) : projectError ? (
          <p className="faint">{projectError}</p>
        ) : (
          <div className="skeleton" style={{ height: 200 }} />
        )
      ) : versions === null ? (
        <div className="skeleton" style={{ height: 200 }} />
      ) : versions.length === 0 ? (
        <Empty title={t("browse.no_versions")} />
      ) : (
        <>
          <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
            {channels.length > 1 && (
              <Seg value={chan} onChange={setChan} options={(["all", ...channels] as const).map((c) => ({ value: c, label: t(`browse.chan.${c}`) }))} />
            )}
            {gameVersions.length > 1 && (
              <Select
                value={gv}
                className="ver-filter"
                searchable={gameVersions.length > 10}
                onChange={setGv}
                options={[{ value: "", label: t("browse.all_game_versions") }, ...gameVersions.map((g) => ({ value: g, label: g }))]}
              />
            )}
            {loaderList.length > 1 && (
              <Select value={ld} className="ver-filter" onChange={setLd} options={[{ value: "", label: t("browse.all_loaders") }, ...loaderList.map((l) => ({ value: l, label: catName(l) }))]} />
            )}
          </div>
          {shown.length === 0 ? (
            <Empty title={t("browse.nothing")} />
          ) : (
            <div className="list">
              {shown.slice(0, limit).map((v: Json) => (
                <div key={v.id} className="list-row">
                  <span className={`badge vt ${v.version_type === "release" ? "green" : v.version_type === "beta" ? "yellow" : "red"}`}>{t(`browse.vt.${v.version_type as "release" | "beta" | "alpha"}`)}</span>
                  <div className="grow" style={{ minWidth: 0 }}>
                    <b className="ellipsis" style={{ display: "block" }}>
                      {v.name || v.version_number}
                    </b>
                    <small className="faint ellipsis" style={{ display: "block" }}>
                      {(v.game_versions as string[]).slice(-6).join(", ")} · {date(v.date_published)}
                    </small>
                  </div>
                  <div className="row" style={{ gap: 4 }}>
                    {(v.loaders as string[]).slice(0, 3).map((l) =>
                      ["fabric", "quilt", "forge", "neoforge"].includes(l) ? <LoaderBadge key={l} loader={l as never} /> : <span key={l} className="badge">{catName(l)}</span>,
                    )}
                  </div>
                  <button className="btn sm" disabled={!canInstall || props.busy} onClick={() => props.onInstall(v.id)}>
                    <Download size={14} />
                  </button>
                </div>
              ))}
            </div>
          )}
          {shown.length > limit && (
            <button className="btn" style={{ alignSelf: "center" }} onClick={() => setLimit((n) => n + 50)}>
              {t("browse.load_more")}
            </button>
          )}
        </>
      )}
    </Modal>
  );
}
