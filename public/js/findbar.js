/** VS Code / Notepad++ style find & replace widget, backed by CodeMirror's search cursor. */

import { h, icon, toast } from './ui.js';

const OPT_KEY = 'loupe.findbar.v1';
const HIST_KEY = 'loupe.findbar.history.v1';

// Carry over find/replace options and history from the previous name.
for (const [from, to] of [
  ['filedock.findbar.v1', OPT_KEY],
  ['filedock.findbar.history.v1', HIST_KEY],
]) {
  try {
    const value = localStorage.getItem(from);
    if (value && !localStorage.getItem(to)) localStorage.setItem(to, value);
  } catch { /* storage unavailable: defaults are fine */ }
}

const MAX_MATCHES = 5000;
const MAX_HISTORY = 20;

const escapeRegExp = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const cmp = CodeMirror.cmpPos;

export class FindBar {
  constructor({ cm, host }) {
    this.cm = cm;
    this.host = host;
    this.visible = false;
    this.matches = [];
    this.index = -1;
    this.overlay = null;
    this.timer = null;
    this.historyMenu = null;

    this.caseSensitive = false;
    this.wholeWord = false;
    this.regex = false;
    this.extended = false;
    try {
      const saved = JSON.parse(localStorage.getItem(OPT_KEY) || '{}');
      for (const key of ['caseSensitive', 'wholeWord', 'regex', 'extended']) {
        if (typeof saved[key] === 'boolean') this[key] = saved[key];
      }
    } catch { /* storage unavailable: defaults are fine */ }
    try {
      const history = JSON.parse(localStorage.getItem(HIST_KEY) || '{}');
      this.findHistory = Array.isArray(history.find) ? history.find : [];
      this.replaceHistory = Array.isArray(history.replace) ? history.replace : [];
    } catch {
      this.findHistory = [];
      this.replaceHistory = [];
    }

    this._build();
    cm.on('change', () => { if (this.visible) this._scheduleUpdate(); });
    document.addEventListener('mousedown', (e) => {
      if (this.historyMenu && !this.historyMenu.contains(e.target)) this._closeHistory();
    });
  }

  // -------------------------------------------------------------- DOM

  _field(input, history, onPick) {
    const drop = h('button', {
      class: 'find-history-btn',
      title: '历史记录',
      onClick: (e) => { e.stopPropagation(); this._openHistory(input, history, onPick); },
    }, icon('chevron-down'));
    return h('div', { class: 'find-field' }, drop, input);
  }

  _build() {
    this.input = h('input', {
      type: 'text',
      placeholder: '查找…',
      spellcheck: 'false',
      autocomplete: 'off',
      oninput: () => this._scheduleUpdate(),
      onkeydown: (e) => this._onFindKey(e),
    });
    this.replaceInput = h('input', {
      type: 'text',
      placeholder: '替换…',
      spellcheck: 'false',
      autocomplete: 'off',
      onkeydown: (e) => this._onReplaceKey(e),
    });
    this.count = h('span', { class: 'find-count', text: '' });

    this.expandBtn = h('button', {
      class: 'find-expand',
      title: '展开 / 收起替换',
      onClick: () => this._showReplace(this.replaceRow.hidden),
    }, icon('chevron-right'));
    this.prevBtn = h('button', {
      class: 'icon-btn small', title: '上一个 (Shift+Enter)', onClick: () => this.findNext(-1),
    }, icon('arrow-up'));
    this.nextBtn = h('button', {
      class: 'icon-btn small', title: '下一个 (Enter)', onClick: () => this.findNext(1),
    }, icon('arrow-down'));
    this.closeBtn = h('button', {
      class: 'icon-btn small', title: '关闭 (Esc)', onClick: () => this.close(),
    }, icon('x'));

    this.replaceBtn = h('button', {
      class: 'icon-btn small', title: '替换当前 (在替换框按 Enter)', onClick: () => this.replaceCurrent(),
    }, icon('replace'));
    this.replaceAllBtn = h('button', {
      class: 'icon-btn small', title: '全部替换', onClick: () => this.replaceAll(),
    }, icon('replace-all'));

    this.caseBtn = this._option('Aa', '区分大小写', 'caseSensitive');
    this.wordBtn = this._option('ab', '全字匹配', 'wholeWord');
    this.regexBtn = this._option('.*', '正则表达式', 'regex');
    this.extendedBtn = this._option('↵', '扩展：\\n \\r \\t \\xHH', 'extended');

    this.replaceRow = h('div', { class: 'find-replace-row', hidden: true },
      this._field(this.replaceInput, 'replaceHistory', (v) => {
        this.replaceInput.value = v;
        this.replaceInput.focus();
      }),
      this.replaceBtn,
      this.replaceAllBtn
    );

    this.el = h('div', { class: 'find-bar', hidden: true },
      h('div', { class: 'find-row' },
        this.expandBtn,
        this._field(this.input, 'findHistory', (v) => {
          this.input.value = v;
          this._update();
          this.input.focus();
        }),
        this.count,
        this.prevBtn,
        this.nextBtn,
        this.closeBtn
      ),
      this.replaceRow,
      h('div', { class: 'find-options' }, this.caseBtn, this.wordBtn, this.regexBtn, this.extendedBtn)
    );
    this.host.appendChild(this.el);
    this._syncButtons();
  }

  _option(label, title, key) {
    return h('button', {
      class: 'find-opt',
      title,
      text: label,
      onClick: () => this._toggle(key),
    });
  }

  _syncButtons() {
    for (const [key, btn] of [
      ['caseSensitive', this.caseBtn], ['wholeWord', this.wordBtn],
      ['regex', this.regexBtn], ['extended', this.extendedBtn],
    ]) {
      btn.classList.toggle('active', this[key]);
    }
    this.expandBtn.classList.toggle('active', !this.replaceRow.hidden);
    this.expandBtn.firstChild.style.transform = this.replaceRow.hidden ? '' : 'rotate(90deg)';
  }

  _saveOptions() {
    try {
      localStorage.setItem(OPT_KEY, JSON.stringify({
        caseSensitive: this.caseSensitive,
        wholeWord: this.wholeWord,
        regex: this.regex,
        extended: this.extended,
      }));
    } catch { /* ignore */ }
  }

  _saveHistory() {
    try {
      localStorage.setItem(HIST_KEY, JSON.stringify({ find: this.findHistory, replace: this.replaceHistory }));
    } catch { /* ignore */ }
  }

  _remember(list, value) {
    if (!value) return;
    const i = list.indexOf(value);
    if (i >= 0) list.splice(i, 1);
    list.unshift(value);
    if (list.length > MAX_HISTORY) list.length = MAX_HISTORY;
    this._saveHistory();
  }

  _toggle(key) {
    this[key] = !this[key];
    this._saveOptions();
    this._syncButtons();
    this._update();
    this.input.focus();
  }

  _showReplace(show) {
    this.replaceRow.hidden = !show;
    this._syncButtons();
    if (show) this.replaceInput.focus();
  }

  // -------------------------------------------------------------- history dropdown

  _closeHistory() {
    if (this.historyMenu) this.historyMenu.remove();
    this.historyMenu = null;
  }

  _openHistory(input, listKey, onPick) {
    this._closeHistory();
    const list = this[listKey];
    if (!list.length) return;
    const menu = h('div', { class: 'find-history' });
    for (const value of list) {
      menu.appendChild(h('button', {
        class: 'find-history-item',
        title: value.replace(/\n/g, '\\n').replace(/\t/g, '\\t'),
        text: value.replace(/\n/g, '↵').replace(/\t/g, '⇥') || '（空）',
        onClick: () => { onPick(value); this._closeHistory(); },
      }));
    }
    input.parentElement.appendChild(menu);
    this.historyMenu = menu;
  }

  // -------------------------------------------------------------- keys

  _onFindKey(e) {
    if (e.key === 'Enter') {
      e.preventDefault();
      this._remember(this.findHistory, this.input.value);
      this.findNext(e.shiftKey ? -1 : 1);
    } else if (e.key === 'F3') {
      e.preventDefault();
      this.findNext(e.shiftKey ? -1 : 1);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      this.close();
    }
  }

  _onReplaceKey(e) {
    if (e.key === 'Enter') {
      e.preventDefault();
      this._remember(this.replaceHistory, this.replaceInput.value);
      this.replaceCurrent();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      this.close();
    }
  }

  // -------------------------------------------------------------- search

  /** Notepad++ extended-mode escapes, also used for regex replacements. */
  _expandEscapes(text) {
    return text.replace(/\\x([0-9a-fA-F]{2})|\\n|\\r|\\t|\\\\/g, (m, hex) => {
      if (hex) return String.fromCharCode(parseInt(hex, 16));
      if (m === '\\n') return '\n';
      if (m === '\\r') return '\r';
      if (m === '\\t') return '\t';
      return '\\';
    });
  }

  _source() {
    let text = this.input.value;
    if (!text) return null;
    if (this.extended) text = this._expandEscapes(text);
    let src = this.regex ? text : escapeRegExp(text);
    if (this.wholeWord) src = `\\b(?:${src})\\b`;
    return src;
  }

  _makeRegex() {
    const src = this._source();
    if (src === null) return null;
    return new RegExp(src, 'gm' + (this.caseSensitive ? '' : 'i'));
  }

  _setCount(text, title = '') {
    this.count.textContent = text;
    this.count.title = title || text;
  }

  _scheduleUpdate() {
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this._update(), 120);
  }

  /** Recompute matches and the highlight overlay for the current document. */
  _update() {
    clearTimeout(this.timer);
    if (this.overlay) {
      this.cm.removeOverlay(this.overlay);
      this.overlay = null;
    }
    this.matches = [];
    this.index = -1;

    let re;
    try {
      re = this._makeRegex();
    } catch (err) {
      this._setCount('正则无效', err.message);
      return;
    }
    if (!re) { this._setCount(''); return; }

    const cursor = this.cm.getSearchCursor(re, { line: this.cm.firstLine(), ch: 0 }, { multiline: true });
    while (this.matches.length < MAX_MATCHES && cursor.findNext()) {
      this.matches.push({ from: cursor.from(), to: cursor.to() });
    }
    this.truncated = this.matches.length >= MAX_MATCHES;

    const overlayRe = this._makeRegex();
    this.overlay = {
      token: (stream) => {
        overlayRe.lastIndex = stream.pos;
        const m = overlayRe.exec(stream.string);
        if (m && m.index === stream.pos) {
          stream.pos += m[0].length || 1;
          return 'searching';
        } else if (m) {
          stream.pos = m.index;
        } else {
          stream.skipToEnd();
        }
      },
    };
    this.cm.addOverlay(this.overlay);
    this._setCount(
      this.matches.length ? `${this.index >= 0 ? this.index + 1 + '/' : ''}${this.matches.length}${this.truncated ? '+' : ''}` : '找不到',
      this.truncated ? `只统计前 ${MAX_MATCHES} 个匹配` : ''
    );
  }

  refresh() {
    if (this.visible) this._update();
  }

  // -------------------------------------------------------------- navigation

  findNext(dir = 1) {
    if (!this.visible) this.open(false);
    this._update();
    if (!this.matches.length) {
      this._setCount(this.input.value ? '找不到' : '');
      return;
    }
    const from = this.cm.getCursor('from');
    const to = this.cm.getCursor('to');
    const isCurrent = (m) => cmp(m.from, from) === 0 && cmp(m.to, to) === 0;
    let idx = -1;
    if (dir > 0) {
      idx = this.matches.findIndex((m) => !isCurrent(m) && cmp(m.from, to) >= 0);
      if (idx < 0) idx = 0;
    } else {
      for (let i = this.matches.length - 1; i >= 0; i--) {
        const m = this.matches[i];
        if (!isCurrent(m) && cmp(m.from, from) < 0) { idx = i; break; }
      }
      if (idx < 0) idx = this.matches.length - 1;
    }
    this._select(idx);
  }

  _select(idx) {
    this.index = idx;
    const m = this.matches[idx];
    if (!m) return;
    this.cm.setSelection(m.from, m.to);
    this.cm.scrollIntoView(m.from, 40);
    this._setCount(`${idx + 1}/${this.matches.length}${this.truncated ? '+' : ''}`);
  }

  // -------------------------------------------------------------- replace

  _replacementFor(match) {
    let text = this.replaceInput.value;
    if (this.regex || this.extended) text = this._expandEscapes(text);
    if (!this.regex) return text;
    const pattern = this._makeRegex();
    if (!pattern) return text;
    const single = new RegExp(pattern.source, pattern.flags.replace('g', ''));
    const found = this.cm.getRange(match.from, match.to);
    try { return found.replace(single, text); } catch { return text; }
  }

  /** Replace the selected match; if none is selected, replace the next one. */
  replaceCurrent() {
    if (!this.visible) this.open(true);
    this._update();
    if (!this.matches.length) {
      toast('找不到可替换的内容', 'info', 1400);
      return;
    }
    const from = this.cm.getCursor('from');
    const to = this.cm.getCursor('to');
    let idx = this.matches.findIndex((m) => cmp(m.from, from) === 0 && cmp(m.to, to) === 0);
    if (idx < 0) idx = this.matches.findIndex((m) => cmp(m.from, to) >= 0);
    if (idx < 0) idx = 0;

    const m = this.matches[idx];
    this.cm.replaceRange(this._replacementFor(m), m.from, m.to);
    this._remember(this.replaceHistory, this.replaceInput.value);
    this._update();
    // Notepad++ / VS Code both jump to the following occurrence after replacing.
    this.findNext(1);
  }

  replaceAll() {
    if (!this.visible) this.open(true);
    this._update();
    if (!this.matches.length) {
      toast(this.input.value ? '没有找到可替换的内容' : '请输入查找内容', 'info', 1600);
      return;
    }
    const count = this.matches.length;
    this.cm.operation(() => {
      // Replace bottom-up so earlier positions stay valid.
      for (let i = this.matches.length - 1; i >= 0; i--) {
        const m = this.matches[i];
        this.cm.replaceRange(this._replacementFor(m), m.from, m.to);
      }
    });
    this._remember(this.replaceHistory, this.replaceInput.value);
    this._update();
    toast(`已替换 ${count}${this.truncated ? '+' : ''} 处`, 'success', 1800);
  }

  // -------------------------------------------------------------- lifecycle

  open(replace = false) {
    this.el.hidden = false;
    this.visible = true;
    this._showReplace(!!replace);
    const sel = this.cm.getSelection();
    if (sel && !sel.includes('\n') && !this.input.value) this.input.value = sel;
    this._syncButtons();
    this._update();
    this.input.focus();
    this.input.select();
  }

  close() {
    if (!this.visible) return;
    this.visible = false;
    this.el.hidden = true;
    this._closeHistory();
    if (this.overlay) {
      this.cm.removeOverlay(this.overlay);
      this.overlay = null;
    }
    if (!this.host.hidden) this.cm.focus();
  }
}
