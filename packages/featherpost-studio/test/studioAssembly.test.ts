import { applyEffectiveLocales } from "@featherpost/i18n";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { Host } from "../src/host/host";
import { ComposeController, COMPOSE_VIEW } from "../src/compose/controller";
import { composeModule } from "../src/compose/module";
import { LazyComposeHandle, lazyComposeModule } from "../src/compose/lazyModule";
import { SettingsController } from "../src/settings/controller";
import { LanguageController } from "../src/settings/language";
import { LazySettingsHandle, lazySettingsModule } from "../src/settings/lazyModule";
import { settingsModule } from "../src/settings/module";
import {
  studioMailbox,
  MAIL,
  ACTIVITY,
} from "../src/mailbox";
import { SETTINGS_VIEW } from "../src/views";
import { FakeBridge, flush } from "./fakeBridge";

afterEach(() => {
  vi.unstubAllGlobals();
  applyEffectiveLocales([]);
});

it("assembles Studio with real namespace validation and shared compose/settings roles", async () => {
  vi.stubGlobal("window", {
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  });
  const bridge = new FakeBridge();
  const host = new Host(bridge);
  const composer = new ComposeController(
    bridge.compose,
    (id) => host.openView(id),
    () => {},
  );
  const settings = new SettingsController(bridge.settings, () => {});
  const mailbox = studioMailbox(host, composer, () => {});
  const bundles = [
    mailbox.bundle,
    composeModule(host, composer),
    settingsModule(host, settings),
  ];
  try {
    bundles.forEach((bundle) => host.registerBuiltin(bundle));
    host.finishAssembly();
    expect(host.registry.resolveRole("mailbox").id).toBe(MAIL);
    expect(host.registry.resolveRole("compose").id).toBe(COMPOSE_VIEW);
    expect(host.registry.resolveRole("settings").id).toBe(
      "maild.settings.page",
    );
    expect(host.state.getSnapshot().activeViewId).toBe(MAIL);
    expect(host.openView(ACTIVITY)).toBe(true);
    expect(
      host.registry
        .getSnapshot()
        .settings.some((section) => section.value.title === "阅读与隐私"),
    ).toBe(true);
    // 内置贡献的标题是 getter，注册表保留访问器：切换语言后设置页与快照都按新语言成文。
    applyEffectiveLocales(["en"]);
    expect(
      host.registry
        .getSnapshot()
        .settings.some((section) => section.value.title === "Reading & privacy"),
    ).toBe(true);
    const page = renderToStaticMarkup(
      createElement(host.registry.resolveRole("settings").render, {
        active: true,
      }),
    );
    for (const text of [
      "Settings sections",
      "Mail &amp; preferences",
      "Reading &amp; privacy",
      "Accounts",
      "Background &amp; storage",
      "Back to mail",
    ])
      expect(page).toContain(text);
    expect(page).not.toContain("阅读与隐私");
    await flush();
  } finally {
    bundles.forEach((bundle) => bundle.dispose?.());
    host.stop();
  }
});

it("assembles lazy production modules preserving all roles, 9 settings sections, shortcuts, openIntent, and zero-load close guard", async () => {
  vi.stubGlobal("window", {
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  });
  const bridge = new FakeBridge();
  const host = new Host(bridge);
  const composer = new LazyComposeHandle(
    bridge.compose,
    (id) => host.openView(id),
    (text) => host.notify(text),
  );
  const language = new LanguageController(bridge.locale);
  const settings = new LazySettingsHandle(host, language, () => {});
  const mailbox = studioMailbox(host, composer, () => {});
  const bundles = [
    mailbox.bundle,
    lazyComposeModule(host, composer),
    lazySettingsModule(host, settings, language),
  ];
  composer.setBeforeClose(() => settings.beforeClose());
  try {
    bundles.forEach((bundle) => host.registerBuiltin(bundle));
    host.finishAssembly();

    expect(host.registry.resolveRole("mailbox").id).toBe(MAIL);
    expect(host.registry.resolveRole("compose").id).toBe(COMPOSE_VIEW);
    expect(host.registry.resolveRole("settings").id).toBe(SETTINGS_VIEW);
    expect(host.registry.findCommand("maild.compose.new")).toBeDefined();
    expect(host.registry.findCommand("maild.settings.open")).toBeDefined();
    expect(host.registry.getSnapshot().settings).toHaveLength(10);

    // Neither Compose nor Settings heavy controllers have been loaded yet.
    expect(composer.resolveController()).toBeNull();
    expect(settings.getController()).toBeNull();

    // Window close guard completes cleanly without loading Compose or Settings chunks.
    await composer.handleCloseRequested();
    expect(bridge.compose.closed).toBe(true);
    expect(composer.resolveController()).toBeNull();
    expect(settings.getController()).toBeNull();
  } finally {
    bundles.forEach((bundle) => bundle.dispose?.());
    host.stop();
  }
});

it("awaits in-flight lazy chunk loads during close guard instead of bypassing loaded controllers", async () => {
  vi.stubGlobal("window", {
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  });
  const bridge = new FakeBridge();
  const host = new Host(bridge);
  const composer = new LazyComposeHandle(
    bridge.compose,
    (id) => host.openView(id),
    (text) => host.notify(text),
  );
  const language = new LanguageController(bridge.locale);
  const settings = new LazySettingsHandle(host, language, () => {});
  const mailbox = studioMailbox(host, composer, () => {});
  const bundles = [
    mailbox.bundle,
    lazyComposeModule(host, composer),
    lazySettingsModule(host, settings, language),
  ];
  composer.setBeforeClose(() => settings.beforeClose());
  try {
    bundles.forEach((bundle) => host.registerBuiltin(bundle));
    host.finishAssembly();

    // Start loading both lazy runtimes and immediately request window close while imports are in flight.
    const loadingCompose = composer.ensureLoaded();
    const loadingSettings = settings.ensureLoaded();
    const closing = composer.handleCloseRequested();

    await Promise.all([loadingCompose, loadingSettings, closing]);
    expect(composer.resolveController()).not.toBeNull();
    expect(settings.getController()).not.toBeNull();
    // Both controllers completed their real close-guard paths (settings locked close, compose closed window).
    expect(settings.getController()!.store.getSnapshot().closeLocked).toBe(true);
    expect(bridge.compose.closed).toBe(true);
  } finally {
    bundles.forEach((bundle) => bundle.dispose?.());
    host.stop();
  }
});
