import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import { createElement, type ComponentType, type ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import ts from "typescript";

const nodeRequire = createRequire(import.meta.url);

// Renders the real button with the instance's switch set and its surroundings stubbed.
function render(experimentalFeaturesEnabled: boolean): string {
  const passthrough = ({ children }: { children?: ReactNode }) =>
    createElement("div", null, children);
  const modules: Record<string, unknown> = {
    react: nodeRequire("react"),
    "react/jsx-runtime": nodeRequire("react/jsx-runtime"),
    "lucide-react": { FileText: () => null },
    urql: { useClient: () => ({}) },
    "@/components/ui/button": {
      Button: ({ children }: { children?: ReactNode }) =>
        createElement("button", null, children),
    },
    "@/components/ui/dialog": {
      Dialog: () => null,
      DialogContent: passthrough,
      DialogDescription: passthrough,
      DialogFooter: passthrough,
      DialogHeader: passthrough,
      DialogTitle: passthrough,
    },
    "@/components/root/job-run-provider": {
      useJobRunToastsOptional: () => null,
    },
    "@/lib/context/global-status-context": { useGlobalStatus: () => () => {} },
    "@/lib/context/instance-features-context": {
      useExperimentalFeaturesEnabled: () => experimentalFeaturesEnabled,
    },
    "@/lib/context/translate-context": {
      useTranslate: () => (key: string) => key,
    },
    "@/lib/graphql/error-message": { userFacingGraphQlErrorMessage: () => "" },
    "@/lib/graphql/queries": { JOB_RUN_FIELDS: "id" },
    "@/lib/utils/job-runs": { normalizeJobRun: () => null },
  };
  const code = ts.transpileModule(
    readFileSync(
      new URL("../../components/common/create-nfo-button.tsx", import.meta.url),
      "utf8",
    ),
    {
      compilerOptions: {
        jsx: ts.JsxEmit.ReactJSX,
        module: ts.ModuleKind.CommonJS,
        target: ts.ScriptTarget.ES2022,
      },
    },
  ).outputText;
  const module = {
    exports: {} as {
      CreateNfoButton: ComponentType<{ titleIds: string[] }>;
    },
  };
  new Function("require", "module", "exports", code)(
    (id: string) => {
      if (!(id in modules)) throw new Error(`unexpected import ${id}`);
      return modules[id];
    },
    module,
    module.exports,
  );
  return renderToStaticMarkup(
    createElement(module.exports.CreateNfoButton, { titleIds: ["title-1"] }),
  );
}

test("Create NFOs is shown only while experimental features are on", () => {
  assert.equal(render(false), "");
  assert.match(render(true), /<button>nfo\.create<\/button>/);
});
