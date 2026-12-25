# DELIBERATELY ORDERED WRONG: copying the whole source tree before installing
# dependencies means any source edit busts the (slow) install layer.
# The "fixed" version should copy only manifests + lockfile first.
FROM node:22-slim
RUN npm i -g pnpm@12.26.0
WORKDIR /repo

COPY . .

RUN pnpm install --frozen-lockfile
RUN pnpm -r build
# Note: requires py/analytics/schema/report.schema.json to exist in context.
RUN pnpm --filter @mock/web bundle

CMD ["node", "apps/web/dist/bundle.js"]
