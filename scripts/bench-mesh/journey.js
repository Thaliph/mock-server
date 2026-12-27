// One user of Online Boutique, for the mesh comparison (#844, docs/bench/mesh-comparison.md): home, browse a product,
// open another one, add it to the cart, check out, and think after each page. scripts/bench-mesh.sh runs it with
// `k6 run -`; the summary goes to stdout as JSON.
//
// A second scenario measures the gateway hop: one connection asks the frontend for /_healthz through the gateway and one
// asks the NodePort of the frontend directly, in turn. The difference is the cost of the gateway.
//
// Environment: BASE (URL of the gateway), DIRECT (URL of the frontend's own NodePort), VUS, WARM and MEASURE (seconds), SEED (the block of the campaign).
import http from 'k6/http';
import exec from 'k6/execution';
import { randomSeed, sleep } from 'k6';
import { Counter, Trend } from 'k6/metrics';

const BASE = __ENV.BASE;
const DIRECT = __ENV.DIRECT;
const WARM = Number(__ENV.WARM);
const MEASURE = Number(__ENV.MEASURE);
const STEPS = ['home', 'browse', 'product', 'cart', 'checkout'];
const THINK_MIN = 3; // seconds: the mean of 3 to 11 s is 7 s, the mean think time of the TPC-W web shop benchmark
const THINK_MAX = 11;
const TIMEOUT = '10s'; // a user leaves a page that takes longer
// The names as the pages write them (HTML-escaped).
const PRODUCTS = [
  ['OLJCESPC7Z', 'Sunglasses'], ['66VCHSJNUP', 'Tank Top'], ['1YMWWN1N4O', 'Watch'], ['L9ECAV7KIM', 'Loafers'],
  ['2ZYFJ3GM2N', 'Hairdryer'], ['0PUK6V6EV0', 'Candle Holder'], ['LS4PSXUNUM', 'Salt &amp; Pepper Shakers'],
  ['9SIQT8TOJO', 'Bamboo Glass Jar'], ['6E92ZMYYFZ', 'Mug'],
];

const stepMs = new Trend('step_ms', true);
const stepErrors = new Counter('step_errors');
const assetErrors = new Counter('asset_errors');
const journeys = new Counter('journeys');
const hopMs = new Trend('hop_ms', true);
const hopErrors = new Counter('hop_errors');

// k6 puts a tagged sub-metric in the summary only when a threshold names it: these always pass.
const thresholds = {
  'step_ms{phase:measured}': ['max>=0'],
  'step_errors{phase:measured}': ['count>=0'],
  'asset_errors{phase:measured}': ['count>=0'],
  'journeys{phase:measured}': ['count>=0'],
  'http_reqs{phase:measured}': ['count>=0'],
  'hop_ms{phase:measured,via:gateway}': ['max>=0'],
  'hop_ms{phase:measured,via:direct}': ['max>=0'],
  'hop_errors{phase:measured}': ['count>=0'],
};
for (const step of STEPS) {
  thresholds[`step_ms{phase:measured,step:${step}}`] = ['max>=0'];
  thresholds[`step_errors{phase:measured,step:${step}}`] = ['count>=0'];
}

export const options = {
  scenarios: {
    shop: { executor: 'constant-vus', vus: Number(__ENV.VUS), duration: `${WARM + MEASURE}s`, gracefulStop: '12s' },
    hop: { executor: 'constant-vus', vus: 1, duration: `${WARM + MEASURE}s`, gracefulStop: '0s', exec: 'hop' },
  },
  thresholds,
  noVUConnectionReuse: true, // a new user has new connections; within the journey they stay open
  batch: 6, // the connections that a browser opens to one HTTP/1.1 host
  batchPerHost: 6,
  summaryTrendStats: ['count', 'avg', 'min', 'med', 'p(50)', 'p(95)', 'p(99)', 'max'],
  systemTags: ['status', 'method'], // no url tag: product pages would multiply the series
};

function tagsNow(step) {
  const s = (Date.now() - exec.scenario.startTime) / 1000;
  return { step, phase: s < WARM ? 'warmup' : s < WARM + MEASURE ? 'measured' : 'after' };
}

// The page of a step, redirects included, then the assets that the user's empty cache does not hold. True when the
// page is right.
function open(step, method, path, form, wanted, cache) {
  const tags = tagsNow(step);
  let res = http.request(method, BASE + path, form, { redirects: 0, timeout: TIMEOUT, tags });
  let ms = res.timings.connecting + res.timings.duration;
  for (let hop = 0; hop < 3 && res.status >= 300 && res.status < 400; hop++) {
    res = http.get(absolute(res.headers.Location), { redirects: 0, timeout: TIMEOUT, tags });
    ms += res.timings.connecting + res.timings.duration;
  }
  const body = res.body || '';
  const missing = wanted.filter((text) => !body.includes(text));
  const ok = res.status === 200 && missing.length === 0;
  stepErrors.add(ok ? 0 : 1, tags);
  // A page that failed has no latency: a refused connection takes 0 ms, and must not make a gateway look fast.
  if (ok) stepMs.add(ms, tags);
  if (!ok) {
    console.warn(`${step}: status ${res.status} ${res.error} missing ${JSON.stringify(missing)}`);
    return false;
  }
  const assets = [...new Set(Array.from(body.matchAll(/(?:src|href)=["'](\/static\/[^"']+)["']/g), (m) => m[1]))]
    .filter((asset) => !cache.has(asset));
  if (assets.length > 0) {
    const params = { timeout: TIMEOUT, tags: { ...tags, step: 'asset' }, responseType: 'none' };
    const got = http.batch(assets.map((asset) => ['GET', BASE + asset, null, params]));
    assetErrors.add(got.filter((r) => r.status !== 200).length, tags);
    assets.forEach((asset) => cache.add(asset));
  }
  return true;
}

function absolute(location) {
  return location.startsWith('http') ? location : BASE + location;
}

function think() {
  sleep(THINK_MIN + Math.random() * (THINK_MAX - THINK_MIN));
}

export default function () {
  // The same users, products and think times for every configuration of a block.
  randomSeed(Number(__ENV.SEED) * 1e8 + exec.vu.idInTest * 1e4 + exec.vu.iterationInInstance);
  // The users do not arrive together: spread over one journey (5 pages, 7 s each).
  if (exec.vu.iterationInInstance === 0) sleep(Math.random() * 35);
  const cache = new Set();
  const first = Math.floor(Math.random() * PRODUCTS.length);
  const second = (first + 1 + Math.floor(Math.random() * (PRODUCTS.length - 1))) % PRODUCTS.length;
  const [seenId, seenName] = PRODUCTS[first];
  const [id, name] = PRODUCTS[second];

  if (!open('home', 'GET', '/', null, ['Hot Products', ...PRODUCTS.map((p) => p[1])], cache)) return think();
  think();
  if (!open('browse', 'GET', `/product/${seenId}`, null, [seenName, 'Add To Cart'], cache)) return think();
  think();
  if (!open('product', 'GET', `/product/${id}`, null, [name, 'Add To Cart'], cache)) return think();
  think();
  if (!open('cart', 'POST', '/cart', { product_id: id, quantity: '1' }, ['Cart (1)', name], cache)) return think();
  think();
  const order = {
    email: 'someone@example.com', street_address: '1600 Amphitheatre Parkway', zip_code: '94043',
    city: 'Mountain View', state: 'CA', country: 'United States', credit_card_number: '4432801561520454',
    credit_card_expiration_month: '1', credit_card_expiration_year: String(new Date().getFullYear() + 1),
    credit_card_cvv: '672',
  };
  if (!open('checkout', 'POST', '/cart/checkout', order, ['Your order is complete!'], cache)) return think();
  journeys.add(1, tagsNow('checkout'));
  think();
}

export function hop() {
  // One iteration for the whole run: noVUConnectionReuse closes the connections at the end of an iteration.
  for (let i = 0; ; i++) {
    const routes = [['gateway', BASE], ['direct', DIRECT]];
    for (const [via, base] of i % 2 ? routes : routes.reverse()) {
      const { phase } = tagsNow('hop');
      const res = http.get(`${base}/_healthz`, { timeout: TIMEOUT, tags: { step: 'hop', phase: 'probe' } });
      const ok = res.status === 200 && res.body === 'ok';
      if (ok) hopMs.add(res.timings.duration, { via, phase });
      hopErrors.add(ok ? 0 : 1, { via, phase });
      sleep(0.1);
    }
  }
}

export function handleSummary(data) {
  return { stdout: JSON.stringify(data) };
}
