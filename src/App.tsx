import { lazy, Suspense } from "react";
import { errorOf } from "./lib/api";
import { errText, t } from "./lib/i18n";
import { init, setState, useStore } from "./lib/store";
import { scheduleUpdateChecks } from "./lib/updater";
import { initLia } from "./lib/lia";
import { CrashDialog, DropHandler, Sidebar, TitleBar, Toasts } from "./components/Shell";
import { NewInstanceModal } from "./components/NewInstance";
import { ConfirmHost, Empty } from "./components/ui";
import { Home } from "./pages/Home";
import { Instances } from "./pages/Instances";
import { InstanceView } from "./pages/InstanceView";
import { Browse } from "./pages/Browse";
import { AddAccount } from "./components/AddAccount";
import { Settings } from "./pages/Settings";
import { Friends } from "./pages/Friends";
import { ForcedUpdate, UpdateModal } from "./components/Update";

let started = false;

/** Старт застосунку. Якщо не вдався, App покаже помилку з кнопкою повтору. */
export async function boot() {
  setState({ initError: null });
  try {
    await init();
  } catch (e) {
    setState({ initError: errText(errorOf(e)) });
    return;
  }
  if (started) return;
  started = true;
  initLia().catch(() => {});
  scheduleUpdateChecks();
}

// 3D-перегляд скінів (three.js) — найважча частина; вантажиться лише на сторінці акаунтів.
const Accounts = lazy(() => import("./pages/Accounts").then((m) => ({ default: m.Accounts })));
const Skins = lazy(() => import("./pages/Skins").then((m) => ({ default: m.Skins })));
const SkinEditor = lazy(() => import("./pages/SkinEditor").then((m) => ({ default: m.SkinEditor })));

function Page() {
  const route = useStore((s) => s.route);
  switch (route.page) {
    case "home":
      return <Home />;
    case "instances":
      return <Instances />;
    case "instance":
      return <InstanceView key={route.id} id={route.id} tab={route.tab} />;
    case "browse":
      return <Browse type={route.type} instanceId={route.instanceId} />;
    case "accounts":
      return (
        <Suspense fallback={<Splash />}>
          <Accounts />
        </Suspense>
      );
    case "skins":
      return (
        <Suspense fallback={<Splash />}>
          <Skins key={route.accountId ?? ""} initialAccount={route.accountId} />
        </Suspense>
      );
    case "skin-editor":
      return (
        <Suspense fallback={<Splash />}>
          <SkinEditor start={route.start} />
        </Suspense>
      );
    case "friends":
      return <Friends />;
    case "settings":
      return <Settings />;
  }
}

export function App() {
  const ready = useStore((s) => s.ready);
  const initError = useStore((s) => s.initError);
  const lang = useStore((s) => s.settings?.language);
  const newInstance = useStore((s) => s.newInstanceOpen);
  const addAccount = useStore((s) => s.addAccountOpen);
  const updateOpen = useStore((s) => s.updateOpen);
  const mustUpdate = useStore((s) => s.mustUpdate);
  return (
    <div className="app" key={lang}>
      <TitleBar />
      <Sidebar />
      <main className="main" inert={mustUpdate}>
        {ready ? (
          <Page />
        ) : initError ? (
          <Empty title={t("app.init_failed")} text={initError}>
            <button className="btn primary" onClick={() => boot()}>
              {t("upd.retry")}
            </button>
          </Empty>
        ) : (
          <Splash />
        )}
      </main>
      {newInstance && <NewInstanceModal />}
      {addAccount && <AddAccount onClose={() => setState({ addAccountOpen: false })} />}
      {updateOpen && !mustUpdate && <UpdateModal />}
      {mustUpdate && <ForcedUpdate />}
      <CrashDialog />
      <ConfirmHost />
      <DropHandler />
      <Toasts />
    </div>
  );
}

function Splash() {
  return (
    <div className="splash" role="status">
      <div className="spinner" style={{ width: 28, height: 28 }} aria-hidden="true" />
      <span className="faint">{t("common.loading")}</span>
    </div>
  );
}
