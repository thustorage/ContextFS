import { registerHooks, stripTypeScriptTypes } from "node:module";
import { readFileSync } from "node:fs";
import { existsSync } from "node:fs";

const piRoot = new URL("../../../thirdparty/pi/", import.meta.url);
const sourceAliases = new Map([
  ["@earendil-works/pi-agent-core", "packages/agent/src/index.ts"],
  ["@earendil-works/pi-ai", "packages/ai/src/index.ts"],
  ["@earendil-works/pi-ai/compat", "packages/ai/src/compat.ts"],
  ["@earendil-works/pi-ai/oauth", "packages/ai/src/oauth.ts"],
  ["@earendil-works/pi-coding-agent", "packages/coding-agent/src/index.ts"],
  ["@earendil-works/pi-tui", "packages/tui/src/index.ts"],
  ["@mariozechner/pi-agent-core", "packages/agent/src/index.ts"],
  ["@mariozechner/pi-ai", "packages/ai/src/index.ts"],
  ["@mariozechner/pi-ai/oauth", "packages/ai/src/oauth.ts"],
  ["@mariozechner/pi-tui", "packages/tui/src/index.ts"],
]);

registerHooks({
  resolve(specifier, context, nextResolve) {
    const source = sourceAliases.get(specifier);
    if (source) {
      return { url: new URL(source, piRoot).href, shortCircuit: true };
    }
    if (specifier.startsWith(".") && specifier.endsWith(".js")) {
      const candidate = new URL(`${specifier.slice(0, -3)}.ts`, context.parentURL);
      if (existsSync(candidate)) {
        return { url: candidate.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url.endsWith(".ts")) {
      const source = readFileSync(new URL(url), "utf8");
      return {
        format: "module",
        source: stripTypeScriptTypes(source, { mode: "strip" }),
        shortCircuit: true,
      };
    }
    return nextLoad(url, context);
  },
});
