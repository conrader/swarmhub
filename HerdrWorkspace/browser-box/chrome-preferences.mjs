import fs from "node:fs";
import path from "node:path";

const [, , profileDir, filesDir, languages] = process.argv;
const defaultDir = path.join(profileDir, "Default");
const file = path.join(defaultDir, "Preferences");

let prefs = {};
try {
  prefs = JSON.parse(fs.readFileSync(file, "utf8"));
} catch (error) {
  if (error.code !== "ENOENT") throw error;
}
if (prefs === null || typeof prefs !== "object" || Array.isArray(prefs)) {
  throw new Error("Chrome Preferences must be a JSON object");
}

prefs.profile = { ...prefs.profile, exit_type: "Normal", exited_cleanly: true };
prefs.intl = { ...prefs.intl, accept_languages: languages, selected_languages: languages };
if (fs.existsSync(filesDir)) {
  prefs.download = { ...prefs.download, default_directory: filesDir, prompt_for_download: false };
  prefs.savefile = { ...prefs.savefile, default_directory: filesDir };
  prefs.selectfile = { ...prefs.selectfile, last_directory: filesDir };
}

fs.mkdirSync(defaultDir, { recursive: true });
const stagingDir = fs.mkdtempSync(path.join(defaultDir, ".swarmhub-prefs-"));
try {
  const stagedFile = path.join(stagingDir, "Preferences");
  fs.writeFileSync(stagedFile, JSON.stringify(prefs), { mode: 0o600 });
  fs.renameSync(stagedFile, file);
} finally {
  fs.rmSync(stagingDir, { recursive: true, force: true });
}
