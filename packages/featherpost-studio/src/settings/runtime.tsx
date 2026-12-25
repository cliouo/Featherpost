import type { ComponentType } from "react";

import type { Host } from "../host/host";
import type { ViewProps } from "../host/types";
import { SettingsController } from "./controller";
import type { LanguageController } from "./language";
import {
  preloadSettingsSection,
  settingsModule,
  SETTINGS_VIEW,
} from "./module";
import "./forms.css";
import "./settings.css";

export { preloadSettingsSection };

export interface SettingsRuntimeInstance {
  controller: SettingsController;
  Page: ComponentType<ViewProps>;
  sections: ReadonlyMap<string, ComponentType<ViewProps>>;
  dispose(): void;
}

/**
 * Instantiates the full Settings controller, view, and section renderers on demand.
 * Co-locates `forms.css` + `settings.css` in exact original cascade order so neither
 * CSS nor `SettingsController` / `providers.ts` / `proxy.ts` / `translation.ts` enters
 * the cold-boot bundle.
 */
export function createSettingsRuntime(
  host: Host,
  language: LanguageController,
  onChanged: () => void,
): SettingsRuntimeInstance {
  const controller = new SettingsController(host.bridge.settings, onChanged);
  const bundle = settingsModule(host, controller, language, {
    attachHostListeners: false,
  });
  const Page = bundle.views!.find((v) => v.id === SETTINGS_VIEW)!.render;
  const sections = new Map<string, ComponentType<ViewProps>>();
  for (const section of bundle.settings ?? []) {
    sections.set(section.id, section.render);
  }
  return {
    controller,
    Page,
    sections,
    dispose: () => {
      bundle.dispose?.();
    },
  };
}
