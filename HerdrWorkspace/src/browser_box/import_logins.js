// Writes saved passwords into the box's Chrome profile while the box is stopped. Runs with
// `node --no-warnings -e` in a one-off container from the box image, with only the profile volume
// mounted and no network. The logins arrive as JSON on stdin and are never printed.
// Chrome on Linux with `--password-store=basic` keeps a password as "v10" + AES-128-CBC with the
// fixed key PBKDF2-SHA1("peanuts", "saltysalt", 1 round), IV of 16 spaces.
// Exit 3 (with NO_PROFILE on stderr): the profile has no password database yet.
"use strict";
const fs = require("node:fs");
const crypto = require("node:crypto");
const { DatabaseSync } = require("node:sqlite");

const FILE = "/profile/Default/Login Data";
function main() {
  if (!fs.existsSync(FILE)) {
    process.stderr.write("NO_PROFILE\n");
    return 3;
  }
  const { logins } = JSON.parse(fs.readFileSync(0, "utf8"));
  const key = crypto.pbkdf2Sync("peanuts", "saltysalt", 1, 16, "sha1");
  const iv = Buffer.alloc(16, " ");
  const encrypt = (text) => {
    const cipher = crypto.createCipheriv("aes-128-cbc", key, iv);
    return Buffer.concat([Buffer.from("v10"), cipher.update(text, "utf8"), cipher.final()]);
  };
  // Chrome's time: microseconds since 1601-01-01.
  const now = (BigInt(Date.now()) + 11644473600000n) * 1000n;
  const db = new DatabaseSync(FILE);
  const columns = db.prepare("PRAGMA table_info(logins)").all();
  if (!columns.some((c) => c.name === "password_value")) {
    process.stderr.write("This Chrome's password database has a form the importer does not know.\n");
    return 4;
  }
  const filler = (type) => (/INT/i.test(type) ? 0 : /BLOB/i.test(type) ? Buffer.alloc(0) : "");
  let added = 0;
  let updated = 0;
  db.exec("BEGIN IMMEDIATE");
  try {
    for (const login of logins) {
      const url = new URL(login.url);
      const realm = `${url.protocol}//${url.host}/`;
      const origin = `${url.protocol}//${url.host}${url.pathname}`;
      const known = db
        .prepare("SELECT id FROM logins WHERE signon_realm = ? AND username_value = ? AND blacklisted_by_user = 0")
        .all(realm, login.username);
      if (known.length > 0) {
        const change = db.prepare(
          "UPDATE logins SET password_value = ?, date_password_modified = ? WHERE id = ?",
        );
        for (const row of known) change.run(encrypt(login.password), now, row.id);
        updated += 1;
        continue;
      }
      const values = {
        origin_url: origin,
        action_url: origin,
        username_element: "",
        username_value: login.username,
        password_element: "",
        password_value: encrypt(login.password),
        submit_element: "",
        signon_realm: realm,
        date_created: now,
        date_last_used: 0,
        date_password_modified: now,
        blacklisted_by_user: 0,
        scheme: 0,
        password_type: 0,
        times_used: 0,
      };
      const names = [];
      const params = [];
      for (const c of columns) {
        if (c.name === "id") continue;
        if (Object.hasOwn(values, c.name)) {
          names.push(c.name);
          params.push(values[c.name]);
        } else if (c.notnull && c.dflt_value === null) {
          names.push(c.name);
          params.push(filler(c.type));
        }
      }
      const marks = names.map(() => "?").join(",");
      db.prepare(`INSERT INTO logins (${names.map((n) => `"${n}"`).join(",")}) VALUES (${marks})`).run(...params);
      added += 1;
    }
    db.exec("COMMIT");
  } catch (error) {
    db.exec("ROLLBACK");
    process.stderr.write(`Could not write the passwords: ${error.message}\n`);
    return 5;
  }
  db.close();
  process.stdout.write(JSON.stringify({ added, updated }) + "\n");
  return 0;
}
process.exitCode = main();
