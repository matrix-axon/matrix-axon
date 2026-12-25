import js from '@eslint/js'
import tseslint from 'typescript-eslint'
import reactHooks from 'eslint-plugin-react-hooks'
import prettier from 'eslint-config-prettier'
import globals from 'globals'

/**
 * ADR 0144 § 4: one module, `src/app-base.ts`, owns where this instance lives
 * on its origin. Each pattern below is a way to drop or double the base that
 * passes every test at the root and breaks only under a path. The rule is the
 * floor, not the proof: it cannot see that a computed `href` went through
 * `appUrl`, which the prefixed Playwright project checks instead.
 */
const SCHEME = '/^(https?|mailto|matrix):/'
const PATHNAME_READ = {
  selector: "MemberExpression[computed=false][property.name='pathname']",
  message:
    'A resolved pathname carries the base path, so comparing it with an app path stops matching under a prefix. Use appPathOf/appPathnameOf from app-base.ts (ADR 0144 § 4).',
}
const BASE_PATH_SYNTAX = [
  {
    selector:
      'CallExpression > MemberExpression.callee[property.name=/^(pushState|replaceState)$/]',
    message:
      'Navigate with navigate(appPath) or the router’s route(appPath), which add the base path (ADR 0144 § 4).',
  },
  {
    selector: `JSXAttribute[name.name='href'] > Literal[value!=${SCHEME}]`,
    message:
      'An in-app link is href={appUrl(path)}; a relative, root-absolute or # href breaks under a base path (ADR 0144 § 4).',
  },
  {
    selector: `JSXAttribute[name.name='href'] > JSXExpressionContainer > Literal[value!=${SCHEME}]`,
    message:
      'An in-app link is href={appUrl(path)}; a relative, root-absolute or # href breaks under a base path (ADR 0144 § 4).',
  },
  {
    selector: `JSXAttribute[name.name='href'] > JSXExpressionContainer > TemplateLiteral[quasis.0.value.raw!=${SCHEME}]`,
    message:
      'An in-app link is href={appUrl(path)}; a relative, root-absolute or # href breaks under a base path (ADR 0144 § 4).',
  },
  {
    selector:
      "CallExpression[callee.name='fetch'] > Literal.arguments[value=/^\\/(?!v1\\/)/]",
    message:
      'A root-absolute fetch ignores the base path. Fetch appUrl(path) for the bundle’s own files (ADR 0144 § 3).',
  },
  {
    selector:
      "CallExpression[callee.name='fetch'] > TemplateLiteral.arguments[quasis.0.value.raw=/^\\/(?!v1\\/)/]",
    message:
      'A root-absolute fetch ignores the base path. Fetch appUrl(path) for the bundle’s own files (ADR 0144 § 3).',
  },
]
const STORAGE_MESSAGE =
  'Browser storage is namespaced by base path: use appLocalStorage(), appSessionStorage() or appIndexedDb() from app-base.ts, or take a Storage parameter (ADR 0144 § 5).'
const BASE_PATH_RULES = {
  'no-restricted-globals': [
    'error',
    ...['localStorage', 'sessionStorage', 'indexedDB'].map((name) => ({
      name,
      message: STORAGE_MESSAGE,
    })),
  ],
  'no-restricted-properties': [
    'error',
    ...['window', 'globalThis', 'self'].flatMap((object) =>
      ['localStorage', 'sessionStorage', 'indexedDB'].map((property) => ({
        object,
        property,
        message: STORAGE_MESSAGE,
      })),
    ),
  ],
}

export default tseslint.config(
  {
    // `src-tauri` is a Rust crate (ADR 0102, M-W12). Its `target/` holds
    // cargo build output, including JavaScript that tauri-build generates and
    // embeds — not ours to lint, and `gen/` is generated schemas.
    ignores: [
      'dist/',
      'src/api/schema.d.ts',
      'src-tauri/target/',
      'src-tauri/gen/',
    ],
  },
  js.configs.recommended,
  tseslint.configs.recommended,
  {
    files: ['**/*.{ts,tsx}'],
    languageOptions: {
      globals: globals.browser,
    },
    plugins: {
      'react-hooks': reactHooks,
    },
    rules: {
      ...reactHooks.configs.recommended.rules,
      // Assumes React state semantics: it forbids writing to anything a hook
      // returned. This app's state is @preact/signals, whose *designed*
      // mutation idiom is `signal.value = x` — including signals reached
      // through the useServices() context hook.
      'react-hooks/immutability': 'off',
      // A debug `console.log` shipped to production in this app once, inside a
      // hot memo, stringifying a room's whole timeline slice on every recompute
      // — caught in review, not by any gate. `info`/`warn`/`error` stay allowed:
      // `reload.ts` and `app-badge.ts` use them as deliberate diagnostics.
      'no-console': ['error', { allow: ['info', 'warn', 'error'] }],
      // The packaged apps other than Android replace `window.confirm` and
      // `window.alert` with a call the shell does not permit, so they reject
      // without showing anything: `/leave` did nothing for a room's last
      // member. Show a dialog of the app's own instead.
      'no-alert': 'error',
    },
  },
  {
    files: ['src/**/*.{ts,tsx}'],
    ignores: [
      'src/**/*.test.{ts,tsx}',
      'src/test/**',
      'src/app-base.ts',
      'src/server-url.ts',
    ],
    rules: {
      ...BASE_PATH_RULES,
      'no-restricted-syntax': ['error', PATHNAME_READ, ...BASE_PATH_SYNTAX],
    },
  },
  {
    // It owns the API base, whose path it reads to join and strip it; the
    // rest of the base path rule still applies.
    files: ['src/server-url.ts'],
    rules: {
      ...BASE_PATH_RULES,
      'no-restricted-syntax': ['error', ...BASE_PATH_SYNTAX],
    },
  },
  {
    // Tests and e2e specs print freely; a stray log there costs nobody.
    files: ['**/*.test.{ts,tsx}', 'e2e/**', 'scripts/**'],
    rules: { 'no-console': 'off' },
  },
  {
    // Scripts the Android shell injects into the WebView (`src-tauri/android/`,
    // ADR 0105). They are plain JavaScript, not TypeScript, and run in the page,
    // so they need the browser globals the `**/*.{ts,tsx}` block above grants
    // only to TypeScript.
    files: ['src-tauri/android/**/*.js'],
    languageOptions: {
      globals: globals.browser,
    },
  },
  {
    // The e2e lane, its config/mock, and local helper scripts run in Node, not
    // the browser.
    files: ['e2e/**', 'playwright.config.ts', 'scripts/**'],
    languageOptions: {
      globals: globals.node,
    },
  },
  prettier,
)
