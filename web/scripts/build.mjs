// Deterministic asset build for the embedded Glue UI shell.
// Produces web/dist/app.js (IIFE, es2020, unminified) and web/dist/app.css.
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import esbuild from "esbuild";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const webDir = path.resolve(scriptDir, "..");
const srcDir = path.join(webDir, "src");
const distDir = path.join(webDir, "dist");

async function main() {
  await rm(distDir, { recursive: true, force: true });
  await mkdir(distDir, { recursive: true });

  const result = await esbuild.build({
    entryPoints: [path.join(srcDir, "main.ts")],
    outfile: path.join(distDir, "app.js"),
    bundle: true,
    format: "iife",
    globalName: "Glue",
    platform: "browser",
    target: ["es2020"],
    minify: false,
    sourcemap: false,
    legalComments: "none",
    treeShaking: true,
    charset: "utf8",
    logLevel: "warning",
    metafile: true,
  });

  const cssSource = await readFile(path.join(srcDir, "app.css"), "utf8");
  const cssOutput = cssSource.endsWith("\n") ? cssSource : `${cssSource}\n`;
  await writeFile(path.join(distDir, "app.css"), cssOutput, "utf8");

  const jsBytes = result.metafile
    ? Object.values(result.metafile.outputs).reduce((sum, output) => sum + output.bytes, 0)
    : 0;
  console.log(
    `built web/dist/app.js (${jsBytes} bytes) and web/dist/app.css (${Buffer.byteLength(cssOutput)} bytes)`,
  );
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
