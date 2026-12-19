// The door: the only way into and out of a browser box.
//  - gate (port 7000): one secret line picks the VNC view / VNC control / tool service in the box.
//  - proxy (port 3128): the box's only route to the internet; refuses private addresses except approved LAN endpoints.
// Node built-ins only.
import net from "node:net";
import dns from "node:dns/promises";
import crypto from "node:crypto";
import { readFile } from "node:fs/promises";
import { networkInterfaces } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const MAX_LINE = 80;
const GATE_TIMEOUT_MS = 5000;
const DEFAULT_PORTS = { view: 5900, control: 5901, tool: 5902, view_h264: 5903, control_h264: 5904 };

function same(a, b) {
  const x = Buffer.from(a);
  const y = Buffer.from(b);
  const padded = Buffer.alloc(Math.max(x.length, y.length, 1));
  const other = Buffer.alloc(padded.length);
  x.copy(padded);
  y.copy(other);
  return crypto.timingSafeEqual(padded, other) && x.length === y.length;
}

export function gate(socket, secrets, options = {}) {
  const host = options.host ?? process.env.SWARMHUB_BOX_HOST ?? "box";
  const ports = options.ports ?? DEFAULT_PORTS;
  let buffer = Buffer.alloc(0);
  let done = false;
  socket.on("error", () => {});
  const timer = setTimeout(() => {
    if (!done) {
      done = true;
      socket.destroy();
    }
  }, GATE_TIMEOUT_MS);
  const onData = (chunk) => {
    if (done) return;
    buffer = Buffer.concat([buffer, chunk]);
    const newline = buffer.indexOf(0x0a);
    if (newline < 0 && buffer.length <= MAX_LINE) return;
    done = true;
    clearTimeout(timer);
    socket.off("data", onData);
    if (newline < 0 || newline + 1 > MAX_LINE) return socket.destroy();
    const line = buffer.subarray(0, newline).toString("latin1");
    const rest = buffer.subarray(newline + 1);
    const prefix = "SWARMHUB ";
    if (!line.startsWith(prefix)) return socket.destroy();
    const given = line.slice(prefix.length);
    let service = null;
    for (const name of ["view", "control", "tool", "view_h264", "control_h264"]) {
      const expected = secrets[name];
      if (typeof expected === "string" && expected.length > 0 && same(given, expected) && service === null) {
        service = name;
      }
    }
    if (service === null || !ports[service]) return socket.destroy();
    socket.pause();
    const upstream = net.connect(ports[service], host);
    upstream.on("error", () => socket.destroy());
    socket.on("close", () => upstream.destroy());
    upstream.on("close", () => socket.destroy());
    upstream.on("connect", () => {
      // The screen's small messages (a key, a pointer move, a damaged region) go out at once, not after Nagle.
      socket.setNoDelay(true);
      upstream.setNoDelay(true);
      socket.write("OK\n");
      if (rest.length) upstream.write(rest);
      socket.pipe(upstream);
      upstream.pipe(socket);
      socket.resume();
    });
  };
  socket.on("data", onData);
  socket.on("close", () => clearTimeout(timer));
}

function ipv4Blocked(a, b, c) {
  return (
    a === 0 || a === 10 || a === 127 ||
    (a === 100 && b >= 64 && b <= 127) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 192 && b === 0 && c === 0) ||
    (a === 198 && (b === 18 || b === 19)) ||
    a >= 224
  );
}

function expandV6(ip) {
  let text = ip.split("%")[0].toLowerCase();
  const tail = text.match(/(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
  if (tail) {
    const [, a, b, c, d] = tail.map(Number);
    text = text.slice(0, tail.index) + ((a << 8) | b).toString(16) + ":" + ((c << 8) | d).toString(16);
  }
  const [head, back] = text.split("::");
  const h = head ? head.split(":") : [];
  const t = back === undefined ? [] : back ? back.split(":") : [];
  const fill = back === undefined ? [] : Array(8 - h.length - t.length).fill("0");
  return [...h, ...fill, ...t].map((x) => parseInt(x || "0", 16));
}

// Canonical text of an address (IPv4-mapped IPv6 becomes plain IPv4) for deny-list matching.
function canon(ip) {
  const bare = String(ip).trim().split("%")[0];
  const kind = net.isIP(bare);
  if (kind === 4) return bare;
  if (kind !== 6) return null;
  const w = expandV6(bare);
  if (w.slice(0, 5).every((x) => x === 0) && w[5] === 0xffff) return `${w[6] >> 8}.${w[6] & 255}.${w[7] >> 8}.${w[7] & 255}`;
  return w.map((x) => x.toString(16)).join(":");
}

// The address as bytes (4 for IPv4, 16 for IPv6), after canon; null when it is not an address.
function bytesOf(ip) {
  const text = canon(ip);
  if (text === null) return null;
  if (net.isIP(text) === 4) return text.split(".").map(Number);
  const w = expandV6(text);
  if (w.length !== 8 || w.some(Number.isNaN)) return null;
  return w.flatMap((x) => [x >> 8, x & 255]);
}

// Entries "address" or "address/bits" (the host's own addresses and IPv6 prefixes), comma separated.
// A malformed entry is dropped.
export function parseDenyList(text) {
  const entries = [];
  for (const item of String(text ?? "").split(",")) {
    const [address, bits, extra] = item.trim().split("/");
    if (extra !== undefined || !address) continue;
    const bytes = bytesOf(address);
    if (!bytes) continue;
    const most = bytes.length * 8;
    const length = bits === undefined ? most : /^\d{1,3}$/.test(bits) ? Number(bits) : NaN;
    if (!(length >= 0 && length <= most)) continue;
    entries.push({ bytes, bits: length });
  }
  return entries;
}

function inEntry(bytes, entry) {
  if (bytes.length !== entry.bytes.length) return false;
  const whole = entry.bits >> 3;
  for (let i = 0; i < whole; i++) if (bytes[i] !== entry.bytes[i]) return false;
  const rest = entry.bits & 7;
  if (rest === 0) return true;
  const mask = (0xff << (8 - rest)) & 0xff;
  return (bytes[whole] & mask) === (entry.bytes[whole] & mask);
}

// deny: the list from parseDenyList (host addresses and prefixes the box must not reach), optional.
export function allowedAddress(ip, deny = null) {
  if (typeof ip !== "string") return false;
  if (deny && deny.length) {
    const bytes = bytesOf(ip);
    if (bytes && deny.some((entry) => inEntry(bytes, entry))) return false;
  }
  return allowedFixed(ip);
}

function allowedFixed(ip) {
  const kind = net.isIP(ip.split("%")[0]);
  if (kind === 4) {
    const [a, b, c] = ip.split(".").map(Number);
    return !ipv4Blocked(a, b, c);
  }
  if (kind !== 6) return false;
  const w = expandV6(ip);
  if (w.length !== 8 || w.some(Number.isNaN)) return false;
  const v4 = [w[6] >> 8, w[6] & 255, w[7] >> 8, w[7] & 255];
  const head5zero = w.slice(0, 5).every((x) => x === 0);
  // ::, ::1, IPv4-mapped ::ffff:a.b.c.d, IPv4-compatible ::a.b.c.d
  if (head5zero && (w[5] === 0xffff || w[5] === 0)) return !ipv4Blocked(v4[0], v4[1], v4[2]) && !(w[5] === 0 && w[6] === 0 && w[7] <= 1);
  // NAT64 64:ff9b::/96 carries an IPv4 address
  if (w[0] === 0x64 && w[1] === 0xff9b && w.slice(2, 6).every((x) => x === 0)) return !ipv4Blocked(v4[0], v4[1], v4[2]);
  if ((w[0] & 0xfe00) === 0xfc00) return false; // unique local fc00::/7
  if ((w[0] & 0xffc0) === 0xfe80) return false; // link local
  if ((w[0] & 0xffc0) === 0xfec0) return false; // site local
  if ((w[0] & 0xff00) === 0xff00) return false; // multicast
  if (w[0] === 0x2002) return !ipv4Blocked(w[1] >> 8, w[1] & 255, w[2] >> 8); // 6to4
  return true;
}

const defaultResolve = async (name) => {
  if (net.isIP(name)) return [name];
  const all = await dns.lookup(name, { all: true });
  return all.map((a) => a.address);
};

// The page Chrome shows for a refused plain-HTTP request. A refusal with a body is rendered as an
// ordinary page; an empty one makes Chrome commit its own chrome-error page, and a navigation to a
// policy-blocked chrome:// page while that error page is still committing crashes Chrome 158.
export const REFUSAL_PAGE =
  "<!doctype html><meta charset=utf-8><title>Blocked by SwarmHub</title>" +
  "<h1>SwarmHub's browser box does not open this address.</h1>" +
  "<p>The box reaches only public websites on ports 80 and 443.</p>\n";
// The same for a request the door could not pass on (an unknown name, a site that did not answer).
export const FAILURE_PAGE =
  "<!doctype html><meta charset=utf-8><title>Not reached</title>" +
  "<h1>SwarmHub's browser box could not reach this address.</h1>\n";

function refuse(socket, code = 403, text = "Forbidden") {
  if (!socket.writable) return socket.destroy();
  const body = Buffer.from(code === 403 ? REFUSAL_PAGE : FAILURE_PAGE);
  socket.end(Buffer.concat([
    Buffer.from(`HTTP/1.1 ${code} ${text}\r\nConnection: close\r\nContent-Type: text/html; charset=utf-8\r\n` +
      `Cache-Control: no-store\r\nContent-Length: ${body.length}\r\n\r\n`),
    body,
  ]));
}

function parseHostPort(text, defaultPort) {
  const m = text.match(/^\[([^\]]+)\](?::(\d+))?$/) ?? text.match(/^([^:]+)(?::(\d+))?$/);
  if (!m) return null;
  return { host: m[1], port: m[2] ? Number(m[2]) : defaultPort };
}

// Keep in sync with validate_lan in browser_box.rs. Invalid configuration
// disables the whole exception list. Never use a DNS answer to grant LAN access.
export function parseLanEndpoints(text, deny = []) {
  const endpoints = new Set();
  if (!text) return endpoints;
  for (const item of text.split(",")) {
    const [ip, port, extra] = item.split(":");
    if (extra !== undefined || !net.isIPv4(ip) || !/^[1-9][0-9]{0,4}$/.test(port) || Number(port) > 65535) return new Set();
    const bytes = bytesOf(ip);
    const [a, b, , d] = bytes;
    const privateV4 = a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168);
    if (!privateV4 || d === 0 || d === 255 || deny.some((entry) => inEntry(bytes, entry))) return new Set();
    endpoints.add(item);
  }
  return endpoints;
}

function matchesLanAuthority(method, target, headers, host, port) {
  const endpoint = `${host}:${port}`;
  if (method === "CONNECT") return target === endpoint;
  // URL normalizes alternate numeric spellings. Require a literal authority
  // and a matching Host so the origin receives only the approved destination.
  const authority = target.match(/^http:\/\/([^/?#]+)/i)?.[1];
  const matches = (value) => value === endpoint || (port === 80 && value === host);
  const hosts = headers.filter((line) => /^host\s*:/i.test(line));
  return matches(authority) && hosts.length === 1 && matches(hosts[0].slice(5).trim());
}

async function checked(resolve, host, port, options) {
  if (!options.ports.has(port)) return null;
  let addresses;
  try {
    addresses = await resolve(host);
  } catch {
    return undefined;
  }
  if (!addresses?.length || !addresses.every((a) => options.allowed(a))) return null;
  return addresses[0];
}

// Docker gives the door exactly two IPv4 interfaces. Only the shared bridge has a
// default route. Confirm both network-scoped aliases before opening either listener.
export function privatePair(routes, interfaces, doors, boxes) {
  const gateways = routes.trim().split("\n").slice(1).map((line) => line.trim().split(/\s+/))
    .filter((fields) => fields[1] === "00000000" && fields[7] === "00000000").map(([name]) => name);
  if (gateways.length !== 1 || doors.length !== 1 || boxes.length !== 1) return null;
  const [host] = doors, [peer] = boxes;
  if (!net.isIPv4(host) || !net.isIPv4(peer) || host === peer || host === "0.0.0.0" || peer === "0.0.0.0") return null;
  const links = Object.entries(interfaces).flatMap(([name, ips]) =>
    (ips ?? []).filter((ip) => ip.family === "IPv4" && !ip.internal).map((ip) => ({ ...ip, name })));
  if (links.length !== 2 || !links.some((link) => link.name === gateways[0])) return null;
  const link = links.find((link) => link.name !== gateways[0] && link.address === host);
  if (!link || links.some((entry) => entry.address === peer)) return null;
  const mask = link.netmask.split(".").map(Number);
  const local = host.split(".").map(Number);
  return peer.split(".").every((b, i) => (Number(b) & mask[i]) === (local[i] & mask[i])) ? { host, peer } : null;
}

async function waitForPair() {
  // The door may be started before the private link and the paired box exist.
  const deadline = Date.now() + 8 * 60_000;
  const resolver = new dns.Resolver({ timeout: 1000, tries: 1 });
  resolver.setServers(["127.0.0.11"]); // Docker's embedded resolver for user-defined networks.
  while (Date.now() < deadline) {
    const [routes, doors, boxes] = await Promise.all([
      readFile("/proc/net/route", "utf8"),
      resolver.resolve4("door").catch(() => []),
      resolver.resolve4("box").catch(() => []),
    ]);
    const pair = privatePair(routes, networkInterfaces(), doors, boxes);
    if (pair) return pair;
    await delay(250);
  }
  throw new Error("door: timed out waiting for the paired box on the private network");
}

export function startProxy(port, pair, resolve = defaultResolve, opts = {}) {
  if (!net.isIPv4(pair?.host) || pair.host === "0.0.0.0" || !net.isIPv4(pair.peer) || pair.peer === "0.0.0.0") {
    throw new Error("door: proxy requires explicit bind and peer addresses");
  }
  const deny = opts.deny ?? parseDenyList(process.env.SWARMHUB_DENY_ADDRESSES);
  const options = {
    lan: parseLanEndpoints(opts.lan ?? process.env.SWARMHUB_ALLOW_LAN_ENDPOINTS, deny),
    ports: opts.ports ?? new Set([80, 443]),
    allowed: opts.allowed ?? ((a) => allowedAddress(a, deny)),
  };
  const server = net.createServer((client) => {
    if (client.remoteAddress !== pair.peer) return client.destroy();
    client.on("error", () => {});
    let buffer = Buffer.alloc(0);
    const timer = setTimeout(() => client.destroy(), 15000);
    const onData = async (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      const end = buffer.indexOf("\r\n\r\n");
      if (end < 0) {
        if (buffer.length > 16384) client.destroy();
        return;
      }
      client.off("data", onData);
      client.pause();
      clearTimeout(timer);
      const head = buffer.subarray(0, end).toString("latin1");
      const body = buffer.subarray(end + 4);
      const [requestLine, ...headerLines] = head.split("\r\n");
      const [method, target, version] = requestLine.split(" ");
      let host, targetPort, forward = null, bodyLeft = 0;
      if (method === "CONNECT") {
        const hp = parseHostPort(target ?? "", 443);
        if (!hp) return refuse(client, 400, "Bad Request");
        ({ host, port: targetPort } = hp);
      } else {
        let url;
        try {
          url = new URL(target);
        } catch {
          return refuse(client, 400, "Bad Request");
        }
        if (url.protocol !== "http:") return refuse(client, 403);
        host = url.hostname.replace(/^\[|\]$/g, "");
        targetPort = url.port ? Number(url.port) : 80;
        // One request per client connection: forward exactly Content-Length body bytes,
        // never anything the client sends after that (no kept-alive request to another host).
        if (headerLines.some((l) => /^transfer-encoding:/i.test(l))) return refuse(client, 501, "Not Implemented");
        const lengths = headerLines.filter((l) => /^content-length:/i.test(l)).map((l) => l.split(":")[1].trim());
        if (lengths.some((v) => !/^\d+$/.test(v) || v !== lengths[0])) return refuse(client, 400, "Bad Request");
        bodyLeft = lengths.length ? Number(lengths[0]) : 0;
        const headers = headerLines.filter((l) => !/^(proxy-connection|proxy-authorization|connection):/i.test(l));
        forward = Buffer.concat([
          Buffer.from(`${method} ${url.pathname}${url.search} ${version ?? "HTTP/1.1"}\r\n${headers.join("\r\n")}\r\nConnection: close\r\n\r\n`, "latin1"),
          body.subarray(0, bodyLeft),
        ]);
        bodyLeft -= Math.min(bodyLeft, body.length);
      }
      // Pin the socket to the literal. Location is passed back to Chrome,
      // which must ask the proxy again for each new destination.
      let address;
      if (options.lan.has(`${host}:${targetPort}`)) {
        if (!matchesLanAuthority(method, target, headerLines, host, targetPort)) return refuse(client);
        address = host;
      } else {
        address = await checked(resolve, host, targetPort, options);
      }
      if (address === undefined) return refuse(client, 502, "Bad Gateway");
      if (address === null) return refuse(client, 403);
      const upstream = net.connect(targetPort, address);
      upstream.on("error", () => refuse(client, 502, "Bad Gateway"));
      client.on("close", () => upstream.destroy());
      upstream.on("close", () => client.destroy());
      upstream.on("connect", () => {
        if (forward) upstream.write(forward);
        else {
          client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
          if (body.length) upstream.write(body);
        }
        if (forward) {
          client.on("data", (chunk) => {
            if (bodyLeft <= 0) return;
            upstream.write(chunk.subarray(0, bodyLeft));
            bodyLeft -= Math.min(bodyLeft, chunk.length);
          });
        } else client.pipe(upstream);
        upstream.pipe(client);
        client.resume();
      });
    };
    client.on("data", onData);
    client.on("close", () => clearTimeout(timer));
  });
  return new Promise((resolveStart, reject) => {
    server.once("error", reject);
    server.listen(port, pair.host, () => resolveStart(server));
  });
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const secrets = {
    view: process.env.SWARMHUB_SECRET_VIEW ?? "",
    control: process.env.SWARMHUB_SECRET_CONTROL ?? "",
    tool: process.env.SWARMHUB_SECRET_TOOL ?? "",
  };
  if (Object.values(secrets).some((s) => s.length < 32)) {
    console.error("door: SWARMHUB_SECRET_VIEW/CONTROL/TOOL must be set");
    process.exit(1);
  }
  if ((process.env.SWARMHUB_SECRET_VIEW_H264 ?? "").length >= 32) {
    secrets.view_h264 = process.env.SWARMHUB_SECRET_VIEW_H264;
  }
  if ((process.env.SWARMHUB_SECRET_CONTROL_H264 ?? "").length >= 32) {
    secrets.control_h264 = process.env.SWARMHUB_SECRET_CONTROL_H264;
  }
  await startProxy(3128, await waitForPair());
  net.createServer((s) => gate(s, secrets)).listen(7000, "0.0.0.0");
}
