import react from "@vitejs/plugin-react";
import type { Plugin } from "vite";
import { defineConfig } from "vitest/config";

const BODY_STYLESHEET_MARKER = "<!-- fp-body-stylesheets -->";

/**
 * Relocate Vite's emitted `<link rel="stylesheet" ...>` tags from `<head>` into `<body>`
 * immediately after `#root`. The inline 3-pane static skeleton inside `#root` can then reach
 * First Contentful Paint immediately without being render-blocked by the full CSS bundle, while
 * the stylesheet still loads before the deferred module bundle mounts React (zero FOUC, zero
 * inline scripts, strict CSP unchanged).
 */
function bodyStylesheetPlugin(): Plugin {
  return {
    name: "fp-body-stylesheet",
    transformIndexHtml: {
      order: "post",
      handler(html) {
        const headMatch = html.match(/<head\b[^>]*>[\s\S]*?<\/head>/i);
        if (!headMatch) {
          return html.replace(BODY_STYLESHEET_MARKER, "");
        }
        const head = headMatch[0];
        const links: string[] = [];
        const updatedHead = head.replace(
          /[ \t]*<link\b[^>]*\brel=(?:"stylesheet"|'stylesheet')[^>]*>\s*/gi,
          (tag) => {
            links.push(tag.trim());
            return "";
          },
        );
        if (links.length === 0) {
          return html.replace(BODY_STYLESHEET_MARKER, "");
        }
        const joined = links.map((tag) => `    ${tag}`).join("\n");
        let output = html.replace(head, updatedHead);
        if (output.includes(BODY_STYLESHEET_MARKER)) {
          output = output.replace(BODY_STYLESHEET_MARKER, joined);
        } else {
          output = output.replace(/<\/body>/i, `${joined}\n  </body>`);
        }
        return output;
      },
    },
  };
}

export default defineConfig({
  plugins: [react(), bodyStylesheetPlugin()],
  clearScreen: false,
  server: { host: "127.0.0.1", port: 1421, strictPort: true },
  // WKWebView 是唯一目标；产物由 crates/maild-ui 在 embedded 形态编进二进制。
  build: { target: "safari15", sourcemap: false, outDir: "dist", emptyOutDir: true },
  test: {
    environment: "node",
    include: ["test/**/*.test.ts"],
    setupFiles: ["./test/setupDom.ts"],
  },
});
