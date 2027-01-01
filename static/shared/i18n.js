/* ── Shared i18n Module ────────────────────── */

import { systemConfig } from "../modules/system-config.js";
import { basePath } from "/shared/base-path.js";

let _translations = {};
let _locale = 'ja';
let _initPromise = null;

export async function initI18n() {
  if (_initPromise) return _initPromise;
  _initPromise = _doInit();
  return _initPromise;
}

/** Language of the last start, if there was one. */
function _storedLocale() {
  try { return localStorage.getItem('animaworks-locale'); } catch { return null; }
}

async function _serverLocale() {
  const data = await systemConfig();
  return data.locale || 'ja';
}

async function _doInit() {
  const stored = _storedLocale();
  if (stored) {
    // Draw in the language of the last start; the server's answer only matters if it differs.
    await loadTranslations(stored);
    _serverLocale().then(async (locale) => {
      if (locale === _locale || _locale !== stored) return;
      localStorage.setItem('animaworks-locale', locale);
      await loadTranslations(locale);
      applyTranslations();
    }).catch(() => {});
    return;
  }
  // First start: fetch the likely dictionary while the server says which one it wants.
  const guess = ['en', 'ko'].find((code) => navigator.language?.startsWith(code)) || 'ja';
  const guessed = loadTranslations(guess);
  const locale = await _serverLocale().catch(() => guess);
  await guessed;
  if (locale !== guess) await loadTranslations(locale);
  localStorage.setItem('animaworks-locale', locale);
}

/** Next to this module's own folder, so a page under `/_v/<version>/` gets a file it can keep. */
function _dictionaryUrl(locale) {
  try {
    const url = new URL(`../i18n/${locale}.json`, import.meta.url);
    if (url.protocol.startsWith('http')) return url.href;
  } catch { /* fall through */ }
  return `${basePath}/i18n/${locale}.json`;
}

async function _fetchDictionary(locale) {
  const url = _dictionaryUrl(locale);
  const res = await fetch(url, url.includes('/_v/') ? {} : { cache: 'no-store' });
  if (!res.ok) throw new Error(`dictionary ${res.status}`);
  return res.json();
}

export async function loadTranslations(locale) {
  _locale = locale;
  document.documentElement.lang = locale;
  try {
    _translations = await _fetchDictionary(locale);
  } catch {
    if (locale !== 'ja') {
      try {
        _translations = await _fetchDictionary('ja');
      } catch { /* use empty dict */ }
    }
  }
}

export function t(key, params = {}) {
  let text = _translations[key] || key;
  for (const [k, v] of Object.entries(params)) {
    text = text.replaceAll(`{${k}}`, v);
  }
  return text;
}

export function applyTranslations() {
  document.querySelectorAll('[data-i18n]').forEach(el => {
    const val = t(el.dataset.i18n);
    if (val !== el.dataset.i18n) el.textContent = val;
  });
  document.querySelectorAll('[data-i18n-placeholder]').forEach(el => {
    const val = t(el.dataset.i18nPlaceholder);
    if (val !== el.dataset.i18nPlaceholder) el.placeholder = val;
  });
  document.querySelectorAll('[data-i18n-title]').forEach(el => {
    const val = t(el.dataset.i18nTitle);
    if (val !== el.dataset.i18nTitle) el.title = val;
  });
  document.querySelectorAll('[data-i18n-aria-label]').forEach(el => {
    const val = t(el.dataset.i18nAriaLabel);
    if (val !== el.dataset.i18nAriaLabel) el.setAttribute('aria-label', val);
  });
}

export function getLocale() {
  return _locale;
}
