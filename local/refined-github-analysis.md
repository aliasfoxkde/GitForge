# Refined-Github Analysis: Architectural Insights for GitForge

## 1. Plugin/Feature Architecture

### Static Module Registry via Side-Effect Imports
- Each feature is a standalone `source/features/<name>.tsx` file
- Features registered by importing side-effects in `source/refined-github.ts`
- Feature manager provides `features.add(url, loader)` handling:
  - Feature enabling/disabling per-option
  - URL-based filtering via `include`/`exclude`/`asLongAs` conditions
  - AbortController lifecycle (each feature gets its own controller)
  - DOM navigation event re-initialization (Turbo/pjax)
  - Broken feature auto-disabling via bisect mechanism
- **308 features** total, 26 GraphQL queries, CSS-only features via `addCssFeature`
- Feature hot-reloading on SPA navigation via `turbo:render`/`soft-nav:react-done` events
- Private features prefixed with `rgh-`, skipped from public options
- Feature renames via `feature-renames.json` with automatic migration
- Bisect mechanism: binary-search feature disabling to isolate breakage

### Feature Run Conditions
```typescript
type RunConditions = {
  asLongAs?: PromisableBooleanFunction[];  // ALL must pass
  include?: PromisableBooleanFunction[];    // AT LEAST ONE must pass
  exclude?: PromisableBooleanFunction[];    // NONE must pass
};
```
Early-exit optimization: sync `true`/`false` returns bypass async evaluation.

### Feature Lifecycle
1. **Initialization**: Feature imports trigger `features.add()` registration
2. **Condition check**: `shouldFeatureRun()` evaluates include/exclude/asLongAs
3. **Token gating**: Optional `requiresToken` guard checks personal access token
4. **DOM observer**: Features use `observe(selector, callback, {signal})` for live DOM updates
5. **Navigation cleanup**: `turbo:before-fetch-request`/`turbo:visit` trigger `unloadAll()`
6. **Re-init**: `turbo:render`/`soft-nav:react-done` restart the do-while loop

### GitForge Design Takeaways
1. **Plugin registry over event bus**: Features declare *where* they run (URL conditions) rather than publishing events. Cleaner than global event system but harder to decouple. GitForge could use a hybrid: URL-based routing for handlers + typed events for inter-feature communication.
2. **Feature-level AbortControllers**: Each feature gets its own controller for clean teardown on navigation. Directly applicable to GitForge's runner lifecycle.
3. **Bisect debugging**: Binary-search feature disabling to isolate breakage. Useful for GitForge's 95%+ coverage target.
4. **`requiresToken` gating**: Features declare token requirements declaratively. GitForge should use this for RBAC at the feature/handler level.
5. **CSS-only features**: Some features are CSS-only (injected via `addCssFeature`). GitForge could support "style-only" CI views.
6. **No per-feature state isolation**: Features share the global DOM, so a broken feature can affect others. GitForge should isolate runner/handler state per-component.
## 2. API Access Patterns: REST v3, GraphQL v4, Caching, Pagination

### REST API (v3)
```typescript
const v3 = memoize(v3uncached, { cacheKey: JSON.stringify });
const v3paginated = async function*(query, options): AsyncGenerator<RestResponse> {
  while (true) {
    const response = await v3(query, options);
    yield response;
    const match = /<(?<url>[^<>]+)>; rel="next"/.exec(response.headers.get('link')!);
    if (match) { query = match.groups!.url; } else { return; }
  }
};
```
- `v3()` memoized globally via `memoize` library (JSON.stringify keys)
- `v3uncached()` handles GET/POST/PUT/PATCH/DELETE with token auth
- Relative URLs resolved against `api3` (supports GHE: `${origin}/api/v3/`)
- Response format: json (default), text, base64
- `ignoreHttpStatus` option for features that work with 404s

### GraphQL API (v4)
```typescript
const v4 = memoize(v4uncached, { /* custom cacheKey */ });
```
- Always POST to `api4` (supports GHE)
- Requires personal token (Bearer auth)
- Auto-wraps bare queries: `repository() {` expands to `query ($owner: String!, $name: String!) { repository(owner: $owner, name: $name) {`
- Extracts `$owner`/`$name` variables from `getRepo()` global state
- Mutations checked against `assertCurrentUser()` to verify token user matches session user
- `allowErrors` option for features that handle GraphQL errors gracefully

### Pagination Strategy
- REST v3: parses `Link` header's `rel="next"` URL for automatic pagination via generator
- v3hasAnyItems(): checks `per_page=1&page=9999` to see if `Link` header exists (single request)
- GraphQL: cursor-based pagination available but not used by refined-github features (limited adoption)

### Caching Architecture
- **`memoize` library**: Global memoization of API calls. Keys from `JSON.stringify`. Invalidation requires new instance.
- **`CachedFunction` from `webext-storage-cache`**: Persistent LRU cache with:
  - `maxAge`: time-based expiration (hours, days, minutes)
  - `staleWhileRevalidate`: background refresh while serving stale data
  - `cacheKey`: custom key (e.g., `cacheByRepo` for repo-scoped keys)
  - `updater`: async function to populate cache on miss
- **`CachedValue`**: For non-function values (e.g., bisect state, broken-features list)
- **`globalCache`**: Extension-wide cache managed via background service worker
- **Hotfix cache**: `broken-features.csv` cached 6h, stale 30d; style hotfixes cached 6h, stale 300d

### Token Management
- Token stored in extension storage, optional per-feature
- `tokenUser` cached: validates token belongs to logged-in user
- `expectTokenScope(scope)`: features can declare required token scope
- Write operations (POST/PUT/PATCH/DELETE, GraphQL mutations) require `assertCurrentUser()` verification

### GitForge Design Takeaways
1. **Unified API client**: refined-github uses a single `api` object for v3 REST and v4 GraphQL. GitForge should do the same - abstract GitHub API version behind a single interface.
2. **Memoize at API level**: Global memoization of identical API calls prevents duplicate requests. GitForge scheduler should memoize pipeline status lookups.
3. **Stale-while-revalidate caching**: Serve stale data while background refreshes. Critical for GitForge's dashboard and runner status pages.
4. **GHE-compatible base URL**: Both v3 and v4 API base URLs resolve to GitHub Enterprise when present. GitForge must support self-hosted GitHub bases.
5. **Pagination via Link header**: REST pagination driven by RFC 5988 Link headers, not page params. GitForge runner should follow Link headers for job results.
6. **Token scope declarations**: Features declare `expectTokenScope('read:project')`. GitForge runner capabilities should declare required API scopes.
7. **CSP bypass for deferred content**: Uses `fetchDom()` with `accept: text/html` header, parses HTML fragments, replaces DOM elements. GitForge sandbox should use similar DOM fragment injection for CI results.
## 3. CI Trigger Patterns, Webhook Events, and SPA Navigation

### SPA Navigation Handling
Refined-github operates as a browser extension on GitHub's SPA (Turbo/React pages). Key patterns:

1. **`soft-nav:start`** - Marks AJAX/SWA navigation start (sets `isInitialLoad = false`)
2. **`turbo:before-fetch-request`** - Triggers `unloadAll()` (feature cleanup on navigation)
3. **`turbo:visit`** - Back/forward navigation triggers cleanup
4. **`turbo:render`**/`soft-nav:react-done` - Restart feature `init()` after DOM update
5. **`soft-nav:payload`** - React page-specific navigation event (via `onReactPageUpdate` helper)

### Event Listener Loop Pattern
```typescript
async function* createEventIterator<T extends Event>(element, eventName, {signal, once}) {
  const queue = [];
  let deferred = Promise.withResolvers<void>();
  const handler = (event) => { queue.push(event); deferred.resolve(); deferred = Promise.withResolvers(); };
  element.addEventListener(eventName, handler, {once});
  while (!signal?.aborted) {
    if (queue.length === 0) await deferred.promise;
    yield queue.shift();
    if (once) break;
  }
  element.removeEventListener(eventName, handler);
}
```
- Debounced event queue: batches events between `await deferred.promise`
- Signal-based cleanup: `AbortSignal` stops iteration, removes listener in `finally`
- Used for: PR merge confirmation, field keydown handling, commit title updates

### Selector Observer Pattern
```typescript
export default function observe(selectors, listener, {signal, stopOnDomReady, once, ancestor}) {
  // Creates MutationObserver + IntersectionObserver + CSS animation hack
  // Watches DOM subtree for matching elements
  // Re-runs listener on each match; supports ancestor tracking up to 4 levels
}
```
- Combines MutationObserver + CSS `@keyframes` animation trick for DOM changes
- `stopOnDomReady`: stop observing after `domLoaded` fires
- `once`: single-match mode
- `ancestor`: up to 4 levels up to find context element
- Animated selector trick: CSS `@keyframes` triggers on any child match, fires once

### Feature Hotfix System
- **Hotfix server**: `refined-github.github.io/yolo/` serves broken-features CSV and style hotfixes
- **Broken features**: Version-specific CSV; cached 6h, stale 30d
- **Style hotfixes**: Per-version CSS overrides (e.g., `style/v123.css`)
- **Local strings hotfix**: JSON file for runtime string replacement
- **Hotfix fetches**: Use background service worker (`messageRuntime`) to bypass CSP restrictions

### CI/Actions Related Features (examples of trigger patterns)
- **`github-actions-indicators`**: Observes `a[class^="prc-ActionList-ActionListContent"]` for live CI status
- **`clean-checks-list`**: Observes `[id$="-list-view-metadata"]` for conversation sidebar updates
- **`pr-commit-cleaner`**: Cleans PR commit messages on PR page load
- **`list-prs-for-file`**: Queries GraphQL to find PRs touching a file, caches per-repo

### GitForge Design Takeaways
1. **Event-driven DOM updates over polling**: refined-github uses MutationObserver + CSS animation trick instead of polling. GitForge runner should prefer event-driven job status updates over polling.
2. **SPA-aware feature lifecycle**: Features must handle Turbo/pjax navigation by cleaning up and re-initializing. GitForge's SPA dashboard should have the same pattern.
3. **Background service worker for CSP-bypassed fetches**: Content scripts can't make cross-origin requests under CSP; background worker handles all API calls via `messageRuntime`. GitForge's sandbox runner should use a similar service worker pattern.
4. **Selector-based routing, not path-based**: Features match on CSS selectors, not URL patterns alone. GitForge could use this for handler dispatch: match DOM context rather than parsing paths.
5. **Event iterator for async event streams**: The `createEventIterator` pattern is a clean way to handle async event streams with cleanup. Directly applicable to GitForge's job lifecycle management.
6. **Version-specific hotfixes**: GitHub changes their DOM/CSS frequently. Refined-github's hotfix system handles this without waiting for extension updates. GitForge's CI integrations should support per-version overrides for GitHub's changing DOM/API.
## 4. Feature Flags, Plugin Architecture, and Build System

### Feature Flag System
- **Per-feature boolean toggle**: `feature:<featureId>` → `true`/`false` (default: `true`)
- **Per-domain options**: `OptionsSyncPerDomain` - different flags per GitHub origin
  - Supports GitHub Enterprise where different repos need different features
  - Options stored in `chrome.storage.local`
- **Feature migrations**: Automatic option migration for renamed/removed features
  - `renamedFeatures.json` maps old names to new names
  - `OptionsSyncPerDomain.migrations.removeUnused` auto-cleans removed feature options
- **Custom CSS**: `customCss` option for user-defined overrides
- **Logging toggle**: `logging`/`logHttp` options for debug output

### Plugin Architecture
- **No dynamic loading**: All features bundled together at build time
- **Import-time registration**: Each feature file calls `features.add()` on import
- **No plugin API surface**: Features interact directly with DOM, API, and other features
- **Shared helpers**: `selector-observer`, `memoize`, `singleton`, `batched-function`, `debounce-fn`
- **No feature inter-dependency declarations**: Features implicitly depend on ordering in `refined-github.ts`
- **Comments like `// Must be before more-file-links` enforce load order**

### Build System
- **tsdown** (Vite-compatible bundler): Produces single bundled output
  - `npm run build:bundle` → `distribution/` with verified bundle
  - `--watch` mode for dev
- **Svelte compilation**: `svelte-check` for `.svelte`/`.svelte.ts` components
- **TypeScript**: `tsc --noEmit` for type checking
- **Parallel builds**: `npm run build` runs svelte + typescript + bundle in parallel via `run-p`
- **Feature metadata**: `build/__snapshots__/features-meta.json` generated at build time
- **Feature entry point**: `source/refined-github.ts` is the single import entry
- **New feature scaffold**: `npm run new <name>` generates feature template

### CI/CD Pipeline (refined-github's own)
```yaml
# test.yml: PR-triggered CI
jobs:
  Security:   # lockfile lint
  Vitest:     # test suite (exclude selectors)
  Verify:     # snapshot verification
  Lint:       # ESLint + codespell
  Types:      # Svelte + TypeScript type check
  Format:     # dprint check
  Build:      # multi-OS bundle (ubuntu, windows)

# release.yml: Manual dispatch release
jobs:
  Version:    # build, tag, draft release
  Chrome:     # Chrome Web Store upload
  Firefox:    # AMO signing + listing

# pr.yml: PR-target workflow
jobs:
  block-ai:           # Block AI-generated PRs
  labels:             # Auto-label merged PRs
  sync:               # Inherit labels from target branch
  no-force-push:      # Warn on force-push with comments
  manifest-version:   # Enforce version = 0.0.0 in PRs
```

### GraphQL Query Files
- **26 `.gql` files** in `source/features/` alongside `.tsx` files
- GraphQL queries co-located with features that need them
- Queries use auto-injected variables (`$owner`, `$name`) from `getRepo()`
- `cacheKey: cacheByRepo` ensures repo-scoped caching
- `allowErrors: true` for features that gracefully handle missing data

### GitForge Design Takeaways
1. **Per-domain feature flags → Per-organization RBAC**: refined-github's `OptionsSyncPerDomain` maps well to GitForge's org-level permission model. Each GitForge deployment could have different feature flags.
2. **Co-located GraphQL queries**: `.gql` files next to `.tsx` features keep queries discoverable. GitForge CI engine should co-locate pipeline schema definitions with handlers.
3. **Build-time feature discovery**: `build/__snapshots__/features-meta.json` is generated at build time. GitForge could generate CI handler metadata at compile time for type-safe routing.
4. **`npm run new` scaffolding**: Automated feature scaffolding reduces friction. GitForge should have `gitforge new handler <name>` for CI event handlers.
5. **No hot-reload of new features**: Since features are import-time registered, adding a feature requires a full reload. GitForge's handler registry should support runtime registration for hot-reload.
6. **Multi-OS build matrix**: refined-github builds on ubuntu + windows. GitForge's sandbox runner should test across host OSes.
7. **Lockfile linting**: Security-focused CI step. GitForge CI should include dependency auditing.
8. **Feature metadata snapshots**: Build-time snapshot of feature list enables programmatic access. GitForge should generate runner capability metadata at build time.
