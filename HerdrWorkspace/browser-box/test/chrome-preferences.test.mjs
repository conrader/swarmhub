import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const writer = fileURLToPath(new URL("../chrome-preferences.mjs", import.meta.url));

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "box-preferences-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const profile = path.join(root, "profile");
  const files = path.join(root, "files");
  const file = path.join(profile, "Default", "Preferences");
  return {
    file,
    files,
    run: () => spawnSync(process.execPath, [writer, profile, files, "pl-PL,pl"]),
  };
}

test("repairs crash markers while preserving unrelated preferences", (t) => {
  const { file, files, run } = fixture(t);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.mkdirSync(files);
  fs.writeFileSync(file, JSON.stringify({
    profile: { exit_type: "Crashed", exited_cleanly: false, name: "Browser Box" },
    intl: { unrelated: true },
    download: { unrelated: true },
    session: { restore_on_startup: 1 },
  }));

  const result = run();
  assert.equal(result.status, 0, result.stderr.toString());
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")), {
    profile: { exit_type: "Normal", exited_cleanly: true, name: "Browser Box" },
    intl: { unrelated: true, accept_languages: "pl-PL,pl", selected_languages: "pl-PL,pl" },
    download: { unrelated: true, default_directory: files, prompt_for_download: false },
    savefile: { default_directory: files },
    selectfile: { last_directory: files },
    session: { restore_on_startup: 1 },
  });
  assert.deepEqual(fs.readdirSync(path.dirname(file)), ["Preferences"]);
});

test("initializes a clean profile on first launch", (t) => {
  const { file, run } = fixture(t);
  const result = run();
  assert.equal(result.status, 0, result.stderr.toString());
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")), {
    profile: { exit_type: "Normal", exited_cleanly: true },
    intl: { accept_languages: "pl-PL,pl", selected_languages: "pl-PL,pl" },
  });
});

test("preserves malformed and non-object Preferences files", (t) => {
  const { file, run } = fixture(t);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  for (const invalid of ['{"profile":', "null", "[]"]) {
    fs.writeFileSync(file, invalid);
    assert.equal(run().status, 1);
    assert.equal(fs.readFileSync(file, "utf8"), invalid);
    assert.deepEqual(fs.readdirSync(path.dirname(file)), ["Preferences"]);
  }
});

test("Chrome launch uses both crash bubble flags and prepares preferences on each attempt", () => {
  const script = fs.readFileSync(new URL("../box-init.sh", import.meta.url), "utf8");
  const flags = script.match(/^CHROME_FLAGS=\(\n([\s\S]*?)^\)/m)?.[1];
  assert.ok(flags);
  for (const flag of [
    "--hide-crash-restore-bubble",
    "--disable-session-crashed-bubble",
    "--no-first-run",
    "--no-default-browser-check",
  ]) {
    assert.ok(flags.split("\n").some((line) => line.trim() === flag), flag);
  }
  assert.match(script, /^run_chrome\(\) \{[\s\S]*?while :; do\n[\s\S]*?node \/opt\/swarmhub\/chrome-preferences\.mjs \/profile \/files [\s\S]*?google-chrome-stable "\$\{CHROME_FLAGS\[@\]\}"/m);
});
