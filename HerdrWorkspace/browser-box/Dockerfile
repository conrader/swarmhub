# Chrome for Linux arm64: checked 2026-12-02, https://dl.google.com/linux/chrome/deb/dists/stable/main/binary-arm64/Packages
# answers 200, so google-chrome-stable is installed on both amd64 and arm64.
# One image, two roles: box (default CMD) and door (`node /opt/swarmhub/door.mjs`).
FROM node:22-bookworm-slim@sha256:be979e5523c76fa4d5ca4ebd3099078f220aa47ec39c48ad5b5df9314debd6eb

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl gnupg tini tzdata tigervnc-standalone-server tigervnc-scraping-server xauth socat fonts-liberation fonts-noto-color-emoji openbox xdotool scrot x11-utils ffmpeg \
 && install -d -m 0755 /etc/apt/keyrings \
 && curl -fsSL https://dl.google.com/linux/linux_signing_key.pub | gpg --dearmor -o /etc/apt/keyrings/google-chrome.gpg \
 && echo "deb [arch=amd64,arm64 signed-by=/etc/apt/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main" > /etc/apt/sources.list.d/google-chrome.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends google-chrome-stable \
 && rm -rf /var/lib/apt/lists/*

RUN npm install -g @playwright/mcp@0.0.86 && npm cache clean --force \
 && test -x /usr/local/bin/playwright-mcp

RUN mkdir -p /etc/opt/chrome/policies/managed /opt/swarmhub \
 && groupadd -g 10001 browser \
 && useradd -u 10001 -g 10001 -m -d /home/browser -s /usr/sbin/nologin browser \
 && install -d -o 10001 -g 10001 -m 0700 /profile /files

COPY policy.json /etc/opt/chrome/policies/managed/swarmhub.json
COPY openbox-rc.xml /opt/swarmhub/openbox-rc.xml
COPY webauthn-proxy-ext /opt/swarmhub/webauthn-proxy-ext
COPY box-init.sh chrome-preferences.mjs door.mjs file-upload.mjs cdp-visual.mjs mcp-proxy.mjs protected-fields.mjs stream-bridge.mjs /opt/swarmhub/
RUN chmod 0755 /opt/swarmhub/box-init.sh /opt/swarmhub/door.mjs /opt/swarmhub/cdp-visual.mjs /opt/swarmhub/mcp-proxy.mjs /opt/swarmhub/stream-bridge.mjs /opt/swarmhub/webauthn-proxy-ext \
 && chmod 0644 /opt/swarmhub/webauthn-proxy-ext/manifest.json /opt/swarmhub/webauthn-proxy-ext/background.js

# The server fills payment cards only into a box that says it hides them (protected-fields.mjs, policy.json).
LABEL io.swarmhub.browser.card-fill="1"

USER 10001:10001
ENV HOME=/home/browser
ENTRYPOINT ["/usr/bin/tini","--"]
CMD ["/opt/swarmhub/box-init.sh"]
