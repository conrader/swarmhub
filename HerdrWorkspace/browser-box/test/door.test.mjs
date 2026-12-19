import test, { mock } from "node:test";
import assert from "node:assert/strict";
import net from "node:net";
import { gate, allowedAddress, startProxy, privatePair, parseDenyList, parseLanEndpoints, REFUSAL_PAGE } from "../door.mjs";

const localPair = { host: "127.0.0.1", peer: "127.0.0.1" };
const secrets = { view: "a".repeat(64), control: "b".repeat(64), tool: "c".repeat(64) };

function listen(handler) {
  return new Promise((resolve) => {
    const server = net.createServer(handler);
    server.listen(0, "127.0.0.1", () => resolve(server));
  });
}
function readAll(socket) {
  return new Promise((resolve) => {
    const chunks = [];
    socket.on("data", (c) => chunks.push(c));
    socket.on("close", () => resolve(Buffer.concat(chunks).toString()));
    socket.on("error", () => {});
  });
}
async function gateRig(extra = {}) {
  const hits = {};
  const backends = {};
  const ports = {};
  for (const name of ["view", "control", "tool"]) {
    backends[name] = await listen((s) => {
      hits[name] = (hits[name] ?? 0) + 1;
      s.write(`hello-${name}\n`);
      s.on("error", () => {});
    });
    ports[name] = backends[name].address().port;
  }
  const front = await listen((s) => gate(s, secrets, { host: "127.0.0.1", ports, ...extra }));
  const close = () => [front, ...Object.values(backends)].forEach((s) => s.close());
  return { hits, front, close, port: front.address().port };
}

test("gate picks the service by secret", async () => {
  const rig = await gateRig();
  for (const name of ["view", "control", "tool"]) {
    const c = net.connect(rig.port, "127.0.0.1");
    c.write(`SWARMHUB ${secrets[name]}\n`);
    const got = await new Promise((resolve) => {
      let buf = "";
      c.on("data", (d) => {
        buf += d;
        if (buf.includes(`hello-${name}\n`)) resolve(buf);
      });
    });
    assert.equal(got, `OK\nhello-${name}\n`);
    c.destroy();
  }
  rig.close();
});

test("gate turns Nagle off both ways once the secret matches", async () => {
  // Without an implementation the spy calls the real method and records each call.
  const spy = mock.method(net.Socket.prototype, "setNoDelay");
  let calls = [];
  try {
    const rig = await gateRig();
    const c = net.connect(rig.port, "127.0.0.1");
    c.write(`SWARMHUB ${secrets.view}\n`);
    await new Promise((resolve) => c.on("data", (d) => String(d).includes("hello-view") && resolve()));
    c.destroy();
    rig.close();
  } finally {
    calls = spy.mock.calls.map((call) => call.arguments[0]);
    spy.mock.restore();
  }
  assert.ok(calls.filter((on) => on === true).length >= 2, `setNoDelay calls: ${calls}`);
});

test("gate closes on a wrong secret without replying", async () => {
  const rig = await gateRig();
  const c = net.connect(rig.port, "127.0.0.1");
  c.write(`SWARMHUB ${"d".repeat(64)}\n`);
  assert.equal(await readAll(c), "");
  assert.equal(Object.keys(rig.hits).length, 0);
  rig.close();
});

test("gate closes after 5 s of silence", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    let destroyed = false;
    const fake = new net.Socket();
    fake.destroy = () => { destroyed = true; return fake; };
    gate(fake, secrets, { host: "127.0.0.1" });
    mock.timers.tick(4999);
    assert.equal(destroyed, false);
    mock.timers.tick(2);
    assert.equal(destroyed, true);
  } finally {
    mock.timers.reset();
  }
});

test("gate refuses a first line over 80 bytes", async () => {
  const rig = await gateRig();
  const c = net.connect(rig.port, "127.0.0.1");
  c.write("SWARMHUB " + "a".repeat(100));
  assert.equal(await readAll(c), "");
  assert.equal(Object.keys(rig.hits).length, 0);
  rig.close();
});

test("gate routes optional view_h264 and control_h264 secrets and rejects empty secret when unset", async (t) => {
  const h264Secrets = {
    ...secrets,
    view_h264: "e".repeat(64),
    control_h264: "f".repeat(64),
  };
  const backends = {};
  const ports = {};
  for (const name of ["view", "control", "tool", "view_h264", "control_h264"]) {
    backends[name] = await listen((s) => {
      s.write(`hello-${name}\n`);
      s.on("error", () => {});
    });
    ports[name] = backends[name].address().port;
  }
  const frontWith = await listen((s) => gate(s, h264Secrets, { host: "127.0.0.1", ports }));
  const frontWithout = await listen((s) => gate(s, secrets, { host: "127.0.0.1", ports }));
  t.after(() => [frontWith, frontWithout, ...Object.values(backends)].forEach((s) => s.close()));

  for (const name of ["view_h264", "control_h264"]) {
    const c = net.connect(frontWith.address().port, "127.0.0.1");
    c.write(`SWARMHUB ${h264Secrets[name]}\n`);
    const got = await new Promise((resolve) => {
      let buf = "";
      c.on("data", (d) => {
        buf += d;
        if (buf.includes(`hello-${name}\n`)) resolve(buf);
      });
    });
    assert.equal(got, `OK\nhello-${name}\n`);
    c.destroy();
  }

  // Without optional h264 secrets configured, an empty secret line must still be rejected.
  const empty = net.connect(frontWithout.address().port, "127.0.0.1");
  empty.write("SWARMHUB \n");
  assert.equal(await readAll(empty), "");
});

for (const ip of ["127.0.0.1", "10.1.2.3", "172.20.0.1", "192.168.1.5", "169.254.169.254", "100.100.1.1", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"])
  test(`proxy refuses ${ip}`, () => assert.equal(allowedAddress(ip), false));

test("proxy allows 93.184.216.34 and 2606:2800:220:1::", () => {
  assert.equal(allowedAddress("93.184.216.34"), true);
  assert.equal(allowedAddress("2606:2800:220:1::"), true);
});

function request(port, text) {
  const c = net.connect(port, "127.0.0.1");
  c.write(text);
  return readAll(c);
}

test("CONNECT to a name resolving to 10.0.0.1 gets 403", async () => {
  const proxy = await startProxy(0, localPair, async () => ["10.0.0.1"]);
  const reply = await request(proxy.address().port, "CONNECT internal.example:443 HTTP/1.1\r\nHost: internal.example:443\r\n\r\n");
  assert.match(reply, /^HTTP\/1\.1 403/);
  proxy.close();
});

test("CONNECT to port 22 gets 403", async () => {
  const proxy = await startProxy(0, localPair, async () => ["93.184.216.34"]);
  const reply = await request(proxy.address().port, "CONNECT example.com:22 HTTP/1.1\r\nHost: example.com:22\r\n\r\n");
  assert.match(reply, /^HTTP\/1\.1 403/);
  proxy.close();
});

test("a name with one private address among public ones gets 403", async () => {
  const proxy = await startProxy(0, localPair, async () => ["93.184.216.34", "192.168.0.9"]);
  const reply = await request(proxy.address().port, "CONNECT mixed.example:443 HTTP/1.1\r\n\r\n");
  assert.match(reply, /^HTTP\/1\.1 403/);
  proxy.close();
});

test("absolute-URI HTTP to a private address gets 403", async () => {
  const proxy = await startProxy(0, localPair, async () => ["10.0.0.1"]);
  const reply = await request(proxy.address().port, "GET http://internal.example/ HTTP/1.1\r\nHost: internal.example\r\n\r\n");
  assert.match(reply, /^HTTP\/1\.1 403/);
  proxy.close();
});

test("a refusal carries a page, so Chrome renders it instead of committing its own error page", async () => {
  const proxy = await startProxy(0, localPair, async () => ["10.0.0.1"]);
  const reply = await request(proxy.address().port, "GET http://internal.example/ HTTP/1.1\r\nHost: internal.example\r\n\r\n");
  const [head, body] = reply.split("\r\n\r\n");
  assert.match(head, /^HTTP\/1\.1 403/);
  assert.match(head, /\r\nContent-Type: text\/html; charset=utf-8/);
  assert.match(head, new RegExp(`\\r\\nContent-Length: ${Buffer.byteLength(REFUSAL_PAGE)}(\\r|$)`));
  assert.equal(body, REFUSAL_PAGE);
  proxy.close();
});

test("an address on the deny list is refused although it is public", () => {
  const deny = parseDenyList("203.0.113.9, 2001:db8::5");
  assert.equal(allowedAddress("93.184.216.34", deny), true);
  assert.equal(allowedAddress("203.0.113.9", deny), false);
  assert.equal(allowedAddress("::ffff:203.0.113.9", deny), false);
  assert.equal(allowedAddress("2001:db8:0:0:0:0:0:5", deny), false);
});

test("deny entries may be CIDR prefixes, IPv6 and IPv4", () => {
  const deny = parseDenyList("2001:db8:1:2::/64,198.51.100.0/24,2001:db8:ffff::7");
  // Any address in the host's /64, however it is written.
  assert.equal(allowedAddress("2001:db8:1:2::1", deny), false);
  assert.equal(allowedAddress("2001:db8:1:2:abcd:ef01:2345:6789", deny), false);
  assert.equal(allowedAddress("2001:DB8:1:2:0:0:0:99", deny), false);
  assert.equal(allowedAddress("2001:db8:1:3::1", deny), true);
  assert.equal(allowedAddress("198.51.100.200", deny), false);
  assert.equal(allowedAddress("::ffff:198.51.100.7", deny), false);
  assert.equal(allowedAddress("198.51.101.1", deny), true);
  // A plain address is still an exact entry.
  assert.equal(allowedAddress("2001:db8:ffff::7", deny), false);
  assert.equal(allowedAddress("2001:db8:ffff::8", deny), true);
  // Odd prefix lengths match on bits, not whole words.
  const odd = parseDenyList("2001:db8:8000::/33");
  assert.equal(allowedAddress("2001:db8:8000::1", odd), false);
  assert.equal(allowedAddress("2001:db8:ffff::1", odd), false);
  assert.equal(allowedAddress("2001:db8:7fff::1", odd), true);
});

test("malformed deny entries are ignored, not fatal", () => {
  const deny = parseDenyList("nonsense,2001:db8::/129,10.0.0.1/33,/64,203.0.113.9/x,,203.0.113.1");
  assert.equal(allowedAddress("203.0.113.9", deny), true);
  assert.equal(allowedAddress("203.0.113.1", deny), false);
  assert.equal(allowedAddress("93.184.216.34", parseDenyList(undefined)), true);
});

test("the proxy refuses a host address from the deny list", async () => {
  const proxy = await startProxy(0, localPair, async () => ["93.184.216.34"], { deny: parseDenyList("93.184.216.34") });
  const reply = await request(proxy.address().port, "CONNECT example.com:443 HTTP/1.1\r\n\r\n");
  assert.match(reply, /^HTTP\/1\.1 403/);
  proxy.close();
});

test("a second request on the same client connection never reaches the first host", async () => {
  const seen = [];
  const origin = await listen((s) => {
    s.on("data", (d) => seen.push(d.toString()));
    s.on("error", () => {});
    s.write("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi");
    setTimeout(() => s.end(), 50);
  });
  const originPort = origin.address().port;
  const proxy = await startProxy(0, localPair, async () => ["127.0.0.1"], { allowed: () => true, ports: new Set([originPort]) });
  const reply = await request(
    proxy.address().port,
    `GET http://first.example:${originPort}/a HTTP/1.1\r\nHost: first.example\r\n\r\n` +
      `GET http://other.example:${originPort}/secret HTTP/1.1\r\nHost: other.example\r\n\r\n`,
  );
  assert.match(reply, /^HTTP\/1\.1 200/);
  const all = seen.join("");
  assert.match(all, /GET \/a /);
  assert.doesNotMatch(all, /other\.example|\/secret/);
  origin.close();
  proxy.close();
});

test("only the door alias on the private link with a paired box is usable", () => {
  const routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask\neth1 00000000 010011AC 0003 0 0 0 00000000\n";
  const addr = (address) => ({ family: "IPv4", address, netmask: "255.255.0.0", internal: false });
  const links = { eth0: [addr("172.18.0.2")], eth1: [addr("172.17.0.2")] };
  const host = "172.18.0.2", peer = "172.18.0.3";
  assert.deepEqual(privatePair(routes, links, [host], [peer]), { host, peer });
  for (const [doors, boxes] of [
    [[], []], [[host], []], [["172.17.0.2"], ["172.17.0.3"]], [[host], ["172.17.0.3"]],
    [[host], [host]], [[host, "172.17.0.2"], [peer]], [["0.0.0.0"], [peer]], [[host], ["::1"]],
  ]) assert.equal(privatePair(routes, links, doors, boxes), null);
  assert.equal(privatePair("", links, [host], [peer]), null);
});

test("proxy binds only the selected address and drops connections from another peer", async (t) => {
  const proxy = await startProxy(0, { host: "127.0.0.1", peer: "127.0.0.2" },
    () => assert.fail("unpaired peer reached request handling"));
  t.after(() => proxy.close());
  assert.equal(proxy.address().address, "127.0.0.1");
  assert.equal(await request(proxy.address().port, "GET http://example.test/ HTTP/1.1\r\n\r\n"), "");
});

test("proxy refuses a missing or wildcard bind or peer address", () => {
  for (const pair of [undefined, {}, { host: "0.0.0.0", peer: "127.0.0.1" }, { host: "127.0.0.1", peer: "0.0.0.0" }]) {
    assert.throws(() => startProxy(0, pair), /requires explicit/);
  }
});

const lan = "192.168.0.1:80,192.168.0.1:8443,192.168.0.140:8006";
const get = (endpoint, host = endpoint) => `GET http://${endpoint}/ HTTP/1.1\r\nHost: ${host}\r\n\r\n`;
const tunnel = (endpoint) => `CONNECT ${endpoint} HTTP/1.1\r\nHost: ${endpoint}\r\n\r\n`;

test("LAN exceptions require an entire list of canonical RFC1918 IPv4 endpoints", () => {
  assert.deepEqual([...parseLanEndpoints(lan)], lan.split(","));
  assert.equal(parseLanEndpoints("10.0.0.1:1,172.31.0.1:65535").size, 2);
  for (const bad of [
    "", "router.local:80", "*:80", "10.0.0.*:80", "10.0.0.1/24:80", "10.0.0.1",
    "10.0.0.1:80-81", "10.0.0.1:080", "10.0.0.1:0", "10.0.0.1:65536", "10.0.0.1:80:81",
    " 10.0.0.1:80", "010.0.0.1:80", "127.0.0.1:80", "0.0.0.0:80", "169.254.169.254:80",
    "100.64.1.1:80", "224.1.1.1:80", "192.168.0.255:80", "255.255.255.255:80", "8.8.8.8:8080",
    "[::]:80", "[::1]:80", "[fe80::1]:80", "[fd00:ec2::254]:80", "[::ffff:10.0.0.1]:80",
  ]) assert.equal(parseLanEndpoints(`${lan},${bad}`).size, 0, bad);
});

test("no LAN configuration leaves HTTP and CONNECT closed", async (t) => {
  assert.equal(parseLanEndpoints(undefined).size, 0);
  const proxy = await startProxy(0, localPair, undefined, { lan: "" });
  t.after(() => proxy.close());
  for (const endpoint of [...lan.split(","), "192.168.0.1:443", "93.184.216.34:8006"]) {
    for (const method of [get, tunnel]) assert.match(await request(proxy.address().port, method(endpoint)), /^HTTP\/1.1 403/);
  }
});

test("door environment allows only listed sockets and rechecks redirect destinations", async (t) => {
  const origin = await listen((s) => {
    s.on("error", () => {});
    s.end("HTTP/1.1 302 Found\r\nLocation: http://192.168.0.2/\r\nContent-Length: 0\r\n\r\n");
  });
  t.after(() => origin.close());
  const connect = net.connect;
  const hits = [];
  t.mock.method(net, "connect", (port, ip) => {
    if (ip === localPair.host) return connect(port, ip);
    hits.push(`${ip}:${port}`);
    return connect(origin.address().port, localPair.host);
  });
  const previous = process.env.SWARMHUB_ALLOW_LAN_ENDPOINTS;
  process.env.SWARMHUB_ALLOW_LAN_ENDPOINTS = lan;
  t.after(() => {
    if (previous === undefined) delete process.env.SWARMHUB_ALLOW_LAN_ENDPOINTS;
    else process.env.SWARMHUB_ALLOW_LAN_ENDPOINTS = previous;
  });
  const proxy = await startProxy(0, localPair, async (host) => net.isIP(host) ? [host] : ["192.168.0.1"], { deny: [] });
  t.after(() => proxy.close());
  const send = (msg) => request(proxy.address().port, msg);
  for (const endpoint of lan.split(",")) {
    assert.match(await send(get(endpoint)), /^HTTP\/1.1 302.*Location: http:\/\/192\.168\.0\.2\//s);
    assert.match(await send(tunnel(endpoint)), /^HTTP\/1.1 200 Connection Established/);
  }
  assert.match(await send(get("192.168.0.1")), /^HTTP\/1.1 302/);
  for (const endpoint of ["192.168.0.2:80", "192.168.0.1:22", "192.168.0.1:443", "192.168.0.1:8006",
    "192.168.0.140:8443", "93.184.216.34:8443", "router.local:80", "router.local:8443"]) {
    for (const method of [get, tunnel]) assert.match(await send(method(endpoint)), /^HTTP\/1.1 403/);
  }
  assert.match(await send(get("192.168.0.1", "192.168.0.2")), /^HTTP\/1.1 403/);
  assert.match(await send(get("0xc0a80001")), /^HTTP\/1.1 403/);
  assert.deepEqual(hits, [...lan.split(",").flatMap((ep) => [ep, ep]), "192.168.0.1:80"]);
});

test("host and Docker gateway denies always override LAN exceptions", async (t) => {
  for (const deny of ["192.168.0.1", "::ffff:192.168.0.1", "192.168.0.0/24"]) {
    const proxy = await startProxy(0, localPair, undefined, { lan, deny: parseDenyList(deny) });
    t.after(() => proxy.close());
    assert.match(await request(proxy.address().port, get("192.168.0.1")), /^HTTP\/1.1 403/);
    assert.match(await request(proxy.address().port, tunnel("192.168.0.1:8443")), /^HTTP\/1.1 403/);
  }
});
