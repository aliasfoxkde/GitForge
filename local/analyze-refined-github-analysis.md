# Refined GitHub Analysis — Architectural & Feature Insights for GitForge

## 1. What Refined GitHub Is

Refined GitHub is a **308-feature browser extension** (Chrome/Firefox/Safari) that enhances the GitHub web UI. It operates as a Content Script + service worker, injecting CSS/JS into GitHub pages.

**Key stats:**
- 308 features across 14 categories (repo header, CI/CD, PRs, file management, comments, code viewing, commits, tags/releases, commits, tags/releases, settings)
- TypeScript + React (dom-chef) + Svelte
- Node 24, npm 12, Vitest, tsdown bundler
- Web Extension Manifest V3
## 2. Architecture & Patterns

### 2.1 Feature Registration Model (`feature-manager.tsx`)
- Each feature is a standalone `.tsx` file in `source/features/`
- Registration via `features.add(import.meta.url, {include, exclude, init, shortcuts, asLongAs, requiresToken, deduplicate})`
- `include`: array of URL/page detectors (`pageDetect.isPRConversation`, `pageDetect.isActionRun`, etc.)
- `exclude`: inverse filters (e.g. skip if only 1 commit)
- `asLongAs`: conditional activation (e.g. requires token scope check)
- `requiresToken`: boolean flag for features needing GitHub API access
- `deduplicate`: CSS class to prevent double-initialization on AJAX navigation
- `init(signal)`: receives an `AbortSignal`; all effects must respect it for clean navigation teardown

### 2.2 Navigation-Aware Lifecycle
- GitHub uses Turbo/SPAs (AJAX navigation). Features auto-teardown on `turbo:before-fetch-request` / `turbo:visit` events
- `AbortController` pattern: each feature gets a controller stored in `currentFeatureControllers` map-of-arrays
- `unloadAll()` on navigation aborts all feature controllers
- Re-init on `turbo:render` / `soft-nav:react-done` events (do-while loop pattern)

### 2.3 DOM Observation (`selector-observer.tsx`)
- `observe(selector, listener, {signal})` — uses MutationObserver + CSS custom animations to detect dynamically injected DOM
- Handles GitHub's TurboDrive/React rendering by watching for CSS animation classes
- `waitForElement(selector, {signal})` — waits for a selector to appear in DOM

### 2.4 API Layer (`github-helpers/api.tsx`)
- `api.v3(path)` — REST v3 API with memoization, auto-repo-scoping, pagination support
- `api.v4(query, variables)` — GraphQL v4 with memoization
- `api.v3paginated(query)` — async generator for paginated REST
- Personal token injection via `Authorization: token ...` header
- Custom `RefinedGitHubApiError` for error handling

### 2.5 Caching (`webext-storage-cache`)
- `CachedFunction('key', {maxAge, staleWhileRevalidate, cacheKey: cacheByRepo})` — repo-scoped memoization
- 1-day max age, 10-day stale revalidation for workflow details
- Bisect system: uses `CachedValue` for feature debugging (binary search for broken features)

### 2.6 Options System (`options-storage.ts`)
- Per-domain options via `OptionsSyncPerDomain`
- Each feature toggle: `feature:${featureId}` boolean
- Auto-migration on version changes (renamed features, type changes)
- Personal tokens stored as array, cleaned up

### 2.7 GraphQL Queries
- 20+ `.gql` files alongside features
- Typed queries for: workflows, commit stats, PR filters, default branch, releases, deployments, etc.
- Queries stored alongside features, loaded at build time

### 2.8 Component System
- Svelte components for reusable UI (tooltip, banner, closing-remarks, timeline-item)
- dom-chef for JSX-based DOM construction
- Portal pattern for rendering tooltips into correct DOM container
## 3. CI/CD & Workflow Features (Most Relevant to GitForge)

### 3.1 Workflow Indicators (`github-actions-indicators.tsx`)
- **Pattern:** Reads `.github/workflows/` tree via GraphQL, parses YAML for cron schedules and `workflow_dispatch:` triggers
- **Cron parsing:** Uses `@fregante/mi-cron` to compute next scheduled run from cron expressions
- **Caching:** 1-day TTL with 10-day stale revalidation, repo-scoped
- **UI:** Shows next scheduled time inline in workflow sidebar; shows play button for dispatchable workflows
- **GitForge insight:** Their workflow discovery approach (read YAML files directly, not API) is more reliable than GitHub's v3 API which is incomplete. They handle the fact that GitHub's v4 API lacks a workflow list endpoint.

### 3.2 Actions Run Removal (`actions-run-removal.tsx`)
- **Pattern:** Extracts cancel/delete actions from a dropdown menu, clones as standalone buttons
- **UI:** Replaces 2-click dropdown interaction with single-click buttons
- **GitForge insight:** UX pattern for surface-level action extraction — useful for runner job cancellation UI

### 3.3 Re-run Workflow (`rerun-workflow.tsx`)
- **Pattern:** Unwraps "Re-run jobs" dropdown into flat buttons; adds keyboard shortcut `r f`
- **Hotkey system:** `registerHotkey('r f', handler, {signal})` — chord-based shortcut registration
- **GitForge insight:** Flat button extraction from dropdowns improves discoverability. Chord shortcuts are ergonomic.

### 3.4 Unclip Checks (`unclip-checks.tsx`)
- **Pattern:** Clicks "Expand checks" button and removes height clamping via CSS class
- **Event delegation:** Uses `delegate()` with signal for cleanup
- **GitForge insight:** Simple CSS-based expansion for collapsed UI sections

### 3.5 PR Commit Lines Changed (`pr-commit-lines-changed.tsx`)
- **Pattern:** GraphQL query to get commit additions/deletions, renders mini diff stat (colored squares)
- **Caching:** Per-commit `CachedFunction` with repo-scoped keys
- **GitForge insight:** Pre-fetching commit metadata and rendering inline stats is valuable for CI status display
## 4. PR & CI Integration Features

### 4.1 Clean Checks List (`clean-checks-list.tsx` + CSS)
- **Pattern:** Prioritizes failing/pending checks, truncates long check names, auto-expands checks panel
- **GitForge insight:** Check prioritization by failure state is critical for CI dashboard UX

### 4.2 PR Filters (`pr-filters.tsx`)
- **Pattern:** Adds draft PR filter, checks filter to dropdown; uses `SearchQuery` class to manipulate GitHub search URL params
- **SearchQuery class:** Full parser/mutator for GitHub's search URL format (handles `is:pr state:open label:` queries)
- **GitForge insight:** Search query manipulation as a library could be generalized for GitForge's pipeline search UI

### 4.3 Update PR from Base Branch (`update-pr-from-base-branch.tsx`)
- **Pattern:** Adds "Update branch | Rebase" button to every PR header
- **GraphQL:** Queries default branch info to validate update operation
- **GitForge insight:** Branch merge/update button in PR header is a common pattern

### 4.4 Clear PR Merge Commit Message (`clear-pr-merge-commit-message.tsx`)
- **Pattern:** Cleans merge commit message by removing duplicate co-authors, branch refs, etc.
- **Integration:** Requires push access check, works on merge confirmation page
- **GitForge insight:** Commit message cleanup as a pipeline post-processing step

### 4.5 One-Click Review Submission (`one-click-review-submission.tsx`)
- **Pattern:** Replaces radio button review type selection with single-click buttons (approve/reject)
- **Deduplication:** `lastSubmission` timestamp prevents double-submissions
- **GitForge insight:** Single-click actions for frequent operations reduce friction

### 4.6 Quick Review (`quick-review.tsx`)
- **Pattern:** Quick-review sidebar buttons, auto-focuses textarea, keyboard shortcut `v` to open
- **Integration:** Uses Svelte component for review popup UI
- **GitForge insight:** Sidebar review shortcuts + keyboard shortcuts improve review throughput

### 4.7 Action PR Link (`action-pr-link.tsx`)
- **Pattern:** Adds link from CI workflow run back to originating PR
- **GitForge insight:** Cross-referencing CI runs to PRs is essential for CI/CD UX

### 4.8 View Last PR Deployment (`view-last-pr-deployment.tsx`)
- **Pattern:** Finds last deployment in PR timeline, adds rocket icon link in header
- **GitForge insight:** Deployment history accessible from PR header improves deploy tracking
## 5. Actionable Insights for GitForge

### 5.1 CI/CD Dashboard Improvements
1. **Workflow YAML parsing:** Instead of relying solely on API for workflow info, read `.github/workflows/` directly via GraphQL/tree API. This gives you cron schedules, dispatch triggers, and environment configs that APIs miss.
2. **Cron next-run display:** Implement cron parsing for showing next scheduled run times inline with workflow listings.
3. **Check status pre-fetching:** Pre-fetch commit metadata (additions/deletions counts) alongside CI status for richer status cards.
4. **Flat action buttons:** Replace multi-click dropdown menus (cancel/delete/re-run) with single-click exposed buttons.

### 5.2 Scheduler & Runner UI Insights
5. **Job action surface extraction:** The `actions-run-removal` pattern of cloning actions from nested dropdown menus into flat sibling buttons.
6. **Keyboard shortcut chords:** `registerHotkey('r f', handler)` chord-based shortcuts are more discoverable and less conflict-prone than single keys.
7. **Deferred content loading:** Load UI fragments on-demand (mouse enter/toggle) reduces initial page weight. Applicable to GitForge's job detail views.

### 5.3 API Design Patterns
8. **Search query manipulation library:** The `SearchQuery` class is a full parser/mutator for search URL format. A generalized version could power GitForge's pipeline/job search.
9. **Memoized API layer:** The `api.v3()` / `api.v4()` memoization with `JSON.stringify` keys. Consider similar request-level deduplication.
10. **Per-domain options with migrations:** Auto-migration, per-origin storage pattern. Ideal for GitForge's settings persistence.
11. **Repo-scoped caching:** Ensures caches don't leak between repositories. Essential for GitForge's CAS and job cache layers.

### 5.4 Feature Architecture for GitForge
12. **Standalone feature modules:** Each feature is a single file with `features.add(import.meta.url, {config})`. Maps to GitForge's plugin architecture.
13. **AbortSignal-based cleanup:** Every `init(signal)` callback receives an AbortSignal. All goroutines/timers/io operations should track an abort signal for clean shutdown.
14. **Deduplicate idempotency:** The `deduplicate` flag prevents double-initialization on SPA navigation. Similar idempotency guards on handler registration prevent duplicate job scheduling.
15. **Conditional activation via `asLongAs`:** Features declare runtime conditions. Maps to GitForge's role-based feature gating.

### 5.5 Error Handling & Debugging
16. **Stack-based error attribution:** `parseFeatureNameFromStack` extracts feature ID from error stack traces. For Go, consider similar stack-based feature/module attribution.
17. **Bisect debugging:** Binary-search feature bisect system is an elegant way to isolate broken features. Consider a similar system for GitForge's plugin ecosystem.
18. **Single-error logging:** Deduplicates by stack trace, extracts feature ID, generates issue URLs with repro info. Applicable to GitForge's structured error reporting.

### 5.6 UI/UX Patterns Worth Adopting
19. **Diff stat mini-bars:** Colored square diff stats (green=added, red=deleted, gray=neutral) are compact and informative.
20. **Tooltip portals:** Renders tooltips into correct DOM container via portal pattern.
21. **Debounce/batch API calls:** Debouncing user-triggered API calls reduces load.
22. **CRON-based scheduling:** Cron expression parsing for workflow scheduling.
