/** Document tab: PDF pages (pdf.js), Word sheet, spreadsheet grid, slide outline, EPUB book. */

import { api } from './api.js';
import { toast, baseName } from './ui.js';

export const DOC_EXTS = new Set([
  'pdf',
  'doc', 'docx', 'docm',
  'xlsx', 'xlsm', 'xls', 'csv', 'tsv',
  'pptx', 'pptm',
  'epub',
]);

const WORD_EXTS = new Set(['doc', 'docx', 'docm']);
const SHEET_EXTS = new Set(['xlsx', 'xlsm', 'xls', 'csv', 'tsv']);
const DECK_EXTS = new Set(['pptx', 'pptm']);
const BOOK_EXTS = new Set(['epub']);

export function isDocumentPath(path) {
  const name = String(path || '').split(/[\\/]/).pop() || '';
  const dot = name.lastIndexOf('.');
  return dot > 0 && DOC_EXTS.has(name.slice(dot + 1).toLowerCase());
}

export function documentKind(path) {
  const name = String(path || '').split(/[\\/]/).pop() || '';
  const dot = name.lastIndexOf('.');
  const ext = dot > 0 ? name.slice(dot + 1).toLowerCase() : '';
  if (ext === 'pdf') return 'pdf';
  if (WORD_EXTS.has(ext)) return 'word';
  if (SHEET_EXTS.has(ext)) return 'sheet';
  if (DECK_EXTS.has(ext)) return 'deck';
  if (BOOK_EXTS.has(ext)) return 'book';
  return '';
}

export function documentLabel(path) {
  switch (documentKind(path)) {
    case 'pdf': return 'PDF 文档';
    case 'word': return 'Word 文档';
    case 'sheet': return /\.(csv|tsv)$/i.test(path) ? 'CSV 表格' : 'Excel 表格';
    case 'deck': return 'PowerPoint 幻灯片';
    case 'book': return 'EPUB 电子书';
    default: return '文档';
  }
}

let pdfjsPromise = null;

function loadPdfjs() {
  if (!pdfjsPromise) {
    pdfjsPromise = import('/vendor/pdfjs/legacy/build/pdf.min.mjs')
      .then((lib) => {
        lib.GlobalWorkerOptions.workerSrc = '/vendor/pdfjs/legacy/build/pdf.worker.min.mjs';
        return lib;
      })
      .catch((err) => {
        pdfjsPromise = null;
        throw err;
      });
  }
  return pdfjsPromise;
}

const MAX_ZOOM = 4;
const MIN_ZOOM = 0.4;
const ROW_H = 24;
const SHEET_OVERSCAN = 16;
const SHEET_WINDOW = 140;

export class DocumentViewer {
  constructor({ onChange } = {}) {
    this.onChange = onChange;
    this.pane = document.getElementById('docPane');
    this.stage = document.getElementById('docStage');
    this.pdfHost = document.getElementById('pdfPages');
    this.sheet = document.getElementById('docSheet');
    this.empty = document.getElementById('docEmpty');
    this.emptyText = this.empty?.querySelector('.image-empty-text');
    this.nameEl = document.getElementById('docName');
    this.counter = document.getElementById('docCounter');
    this.badge = document.getElementById('docFormat');
    this.prevBtn = document.getElementById('docPrev');
    this.nextBtn = document.getElementById('docNext');
    this.zoomOutBtn = document.getElementById('docZoomOut');
    this.fitBtn = document.getElementById('docFit');
    this.zoomInBtn = document.getElementById('docZoomIn');
    this.outline = document.getElementById('docOutline');

    this.sheetView = document.getElementById('sheetView');
    this.sheetTabs = document.getElementById('sheetTabs');
    this.sheetBody = document.getElementById('sheetBody');
    this.sheetGrid = document.getElementById('sheetGrid');
    this.sheetNote = document.getElementById('sheetNote');

    this.deckView = document.getElementById('deckView');
    this.deckRail = document.getElementById('deckRail');
    this.deckSlide = document.getElementById('deckSlide');
    this.deckNote = document.getElementById('deckNote');
    this.deckCanvas = null;
    window.addEventListener('resize', () => this.layoutDeckCanvas());

    this.tab = null;
    this.seq = 0;
    this.mode = '';
    this.pdf = null;
    this.pages = [];
    this.base = null;
    this.zoom = 1;
    this.page = 1;
    this.pageCount = 0;
    this.observer = null;
    this.scrollFrame = 0;

    this.sheets = [];
    this.sheetIndex = 0;
    this.sheetRows = 0;
    this.sheetCols = 0;
    this.sheetColumns = [];
    this.sheetWidths = [];
    this.sheetMerges = [];
    this.sheetWindow = { start: -1, end: -1 };

    this.slides = [];
    this.slide = 1;

    this.chapters = [];
    this.chapter = 1;
    this.bookTitle = '';
    this.bookAuthor = '';

    this.prevBtn?.addEventListener('click', () => this.step(-1));
    this.nextBtn?.addEventListener('click', () => this.step(1));
    this.zoomOutBtn?.addEventListener('click', () => this.zoomBy(1 / 1.2));
    this.zoomInBtn?.addEventListener('click', () => this.zoomBy(1.2));
    this.fitBtn?.addEventListener('click', () => this.fitWidth());
    this.outline?.addEventListener('change', () => {
      const index = Number(this.outline.value) || 0;
      if (this.mode === 'book') this.showChapter(index + 1);
    });

    this.stage?.addEventListener('scroll', () => {
      if (this.mode !== 'pdf') return;
      if (this.scrollFrame) return;
      this.scrollFrame = requestAnimationFrame(() => {
        this.scrollFrame = 0;
        this.syncPage();
      });
    }, { passive: true });

    this.stage?.addEventListener('wheel', (e) => {
      if (this.mode !== 'pdf' || !e.ctrlKey) return;
      e.preventDefault();
      this.zoomBy(e.deltaY < 0 ? 1.12 : 1 / 1.12);
    }, { passive: false });

    this.sheetBody?.addEventListener('scroll', () => {
      if (this.mode !== 'sheet') return;
      this.syncSheetWindow();
    }, { passive: true });

    this.resizeTimer = 0;
    window.addEventListener('resize', () => {
      if (this.mode !== 'pdf') return;
      clearTimeout(this.resizeTimer);
      this.resizeTimer = setTimeout(() => this.relayout(), 160);
    });
  }

  show(tab) {
    this.tab = tab;
    if (this.pane) this.pane.hidden = false;
    if (this.nameEl) this.nameEl.textContent = baseName(tab.path);
    this.load(tab);
  }

  async load(tab) {
    this.reset();
    const seq = ++this.seq;
    const kind = documentKind(tab.path);
    this.setEmpty('正在解析文档…');
    if (!kind) {
      this.setEmpty('不支持的文档格式');
      return;
    }
    try {
      if (kind === 'pdf') await this.loadPdf(tab.path, seq);
      else if (kind === 'word') await this.loadWord(tab.path, seq);
      else if (kind === 'sheet') await this.loadSheet(tab.path, seq);
      else if (kind === 'deck') await this.loadDeck(tab.path, seq);
      else await this.loadBook(tab.path, seq);
      if (seq === this.seq) this.clearEmpty();
    } catch (err) {
      if (seq !== this.seq) return;
      this.setEmpty(`无法打开文档：${err.message}`);
      toast('文档加载失败：' + err.message, 'error', 4200);
    }
  }

  reset() {
    this.mode = '';
    this.page = 1;
    this.pageCount = 0;
    this.zoom = 1;
    this.base = null;
    this.observer?.disconnect();
    this.observer = null;
    for (const entry of this.pages) entry.task?.cancel?.();
    this.pages = [];
    this.pdfHost?.replaceChildren();
    this.sheet?.replaceChildren();
    this.sheetGrid?.replaceChildren();
    this.sheetTabs?.replaceChildren();
    this.deckRail?.replaceChildren();
    this.deckSlide?.replaceChildren();
    this.outline?.replaceChildren();
    if (this.pdfHost) this.pdfHost.hidden = true;
    if (this.sheet) this.sheet.hidden = true;
    if (this.sheetView) this.sheetView.hidden = true;
    if (this.deckView) this.deckView.hidden = true;
    if (this.outline) this.outline.hidden = true;
    if (this.sheetNote) {
      this.sheetNote.hidden = true;
      this.sheetNote.textContent = '';
    }
    if (this.deckNote) {
      this.deckNote.hidden = true;
      this.deckNote.textContent = '';
    }
    this.sheets = [];
    this.slides = [];
    this.chapters = [];
    this.sheetWindow = { start: -1, end: -1 };
    if (this.counter) this.counter.textContent = '';
    if (this.badge) this.badge.hidden = true;
    this.setZoomEnabled(false);
    this.updateNav();
    if (this.pdf) {
      this.pdf.destroy().catch(() => {});
      this.pdf = null;
    }
    this.stage?.scrollTo(0, 0);
  }

  setEmpty(text) {
    if (this.emptyText) this.emptyText.textContent = text;
    if (this.empty) this.empty.hidden = false;
  }

  clearEmpty() {
    if (this.empty) this.empty.hidden = true;
  }

  setZoomEnabled(enabled) {
    for (const btn of [this.zoomInBtn, this.zoomOutBtn, this.fitBtn]) {
      if (btn) btn.hidden = !enabled;
    }
  }

  setBadge(text) {
    if (!this.badge) return;
    this.badge.hidden = false;
    this.badge.textContent = text;
  }

  // ---------------------------------------------------------------- PDF

  async loadPdf(path, seq) {
    const [blob, pdfjs] = await Promise.all([api.rawBlob(path), loadPdfjs()]);
    const data = new Uint8Array(await blob.arrayBuffer());
    const doc = await pdfjs.getDocument({
      data,
      cMapUrl: '/vendor/pdfjs/cmaps/',
      cMapPacked: true,
      isEvalSupported: false,
    }).promise;
    if (seq !== this.seq) {
      doc.destroy().catch(() => {});
      return;
    }
    this.pdf = doc;
    this.mode = 'pdf';
    this.pageCount = doc.numPages;
    if (this.pdfHost) this.pdfHost.hidden = false;
    if (this.sheet) this.sheet.hidden = true;
    this.setZoomEnabled(true);
    this.setBadge('PDF');
    this.stage?.classList.add('loading');
    await this.buildPages(seq);
    this.stage?.classList.remove('loading');
    if (seq === this.seq) this.updateNav();
    this.onChange?.();
  }

  async buildPages(seq) {
    const host = this.pdfHost;
    if (!host) return;
    host.replaceChildren();
    this.pages = [];
    for (let index = 1; index <= this.pageCount; index++) {
      const el = document.createElement('div');
      el.className = 'pdf-page';
      el.dataset.page = String(index);
      const canvas = document.createElement('canvas');
      const label = document.createElement('span');
      label.className = 'pdf-page-num';
      label.textContent = String(index);
      el.append(canvas, label);
      host.append(el);
      this.pages.push({ el, canvas, page: null, rendered: false, rendering: false, task: null });
    }

    const first = await this.pdf.getPage(1);
    if (seq !== this.seq) return;
    this.base = first.getViewport({ scale: 1 });
    this.applyScale();
    this.observePages();
    this.renderVisible();
    await this.renderEntry(this.pages[0], seq);
  }

  scale() {
    if (!this.base) return 1;
    const width = Math.max(280, (this.pdfHost?.clientWidth || this.stage?.clientWidth || 800) - 32);
    return (width / this.base.width) * this.zoom;
  }

  applyScale() {
    const scale = this.scale();
    for (const entry of this.pages) {
      const width = Math.round(this.base.width * scale);
      const height = Math.round(this.base.height * scale);
      entry.el.style.width = width + 'px';
      entry.el.style.height = height + 'px';
      entry.canvas.style.width = width + 'px';
      entry.canvas.style.height = height + 'px';
      entry.rendered = false;
    }
  }

  observePages() {
    this.observer?.disconnect();
    const root = this.stage;
    if (!root || typeof IntersectionObserver === 'undefined') {
      this.pages.forEach((entry) => this.renderEntry(entry, this.seq));
      return;
    }
    this.observer = new IntersectionObserver((items) => {
      for (const item of items) {
        if (!item.isIntersecting) continue;
        const entry = this.pages[Number(item.target.dataset.page) - 1];
        if (entry) this.renderEntry(entry, this.seq);
      }
    }, { root, rootMargin: '900px 0px' });
    for (const entry of this.pages) this.observer.observe(entry.el);
  }

  async renderEntry(entry, seq) {
    if (!entry || entry.rendered || entry.rendering || seq !== this.seq) return;
    entry.rendering = true;
    try {
      if (!entry.page) entry.page = await this.pdf.getPage(Number(entry.el.dataset.page));
      if (seq !== this.seq) return;
      const scale = this.scale();
      const viewport = entry.page.getViewport({ scale });
      const dpr = Math.min(2, window.devicePixelRatio || 1);
      entry.canvas.width = Math.max(1, Math.floor(viewport.width * dpr));
      entry.canvas.height = Math.max(1, Math.floor(viewport.height * dpr));
      entry.canvas.style.width = Math.round(viewport.width) + 'px';
      entry.canvas.style.height = Math.round(viewport.height) + 'px';
      entry.el.style.width = Math.round(viewport.width) + 'px';
      entry.el.style.height = Math.round(viewport.height) + 'px';
      const context = entry.canvas.getContext('2d');
      entry.task = entry.page.render({
        canvasContext: context,
        viewport,
        transform: dpr === 1 ? undefined : [dpr, 0, 0, dpr, 0, 0],
      });
      await entry.task.promise;
      entry.rendered = true;
    } catch (err) {
      if (err && err.name !== 'RenderingCancelledException') {
        entry.el.classList.add('failed');
        entry.el.title = err.message || '页面渲染失败';
      }
    } finally {
      entry.rendering = false;
      entry.task = null;
    }
  }

  zoomBy(factor) {
    if (this.mode !== 'pdf') return;
    const next = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, this.zoom * factor));
    if (Math.abs(next - this.zoom) < 0.001) return;
    this.zoom = next;
    this.relayout();
  }

  fitWidth() {
    if (this.mode !== 'pdf') return;
    this.zoom = 1;
    this.relayout();
  }

  relayout() {
    if (this.mode !== 'pdf' || !this.pages.length) return;
    const current = this.page;
    this.applyScale();
    this.updateNav();
    if (current > 0) {
      const entry = this.pages[current - 1];
      if (entry) this.stage.scrollTop = entry.el.offsetTop - 12;
    }
    this.renderVisible();
  }

  /** Render the pages near the viewport; the observer only fires on changes. */
  renderVisible() {
    if (!this.stage) return;
    const top = this.stage.scrollTop - 900;
    const bottom = this.stage.scrollTop + this.stage.clientHeight + 900;
    for (const entry of this.pages) {
      const offset = entry.el.offsetTop;
      if (offset + entry.el.offsetHeight >= top && offset <= bottom) {
        this.renderEntry(entry, this.seq);
      }
    }
  }

  syncPage() {
    if (!this.stage || !this.pages.length) return;
    const top = this.stage.scrollTop + 48;
    let page = 1;
    for (const entry of this.pages) {
      if (entry.el.offsetTop <= top) page = Number(entry.el.dataset.page);
      else break;
    }
    if (page !== this.page) {
      this.page = page;
      this.updateNav();
      this.onChange?.();
    }
  }

  updateNav() {
    const pdf = this.mode === 'pdf' && this.pageCount > 0;
    const deck = this.mode === 'deck' && this.slides.length > 0;
    const book = this.mode === 'book' && this.chapters.length > 0;
    let text = '';
    if (pdf) text = `${this.page} / ${this.pageCount}`;
    else if (deck) text = `${this.slide} / ${this.slides.length}`;
    else if (book) text = `${this.chapter} / ${this.chapters.length}`;
    if (this.counter) {
      this.counter.textContent = text;
      this.counter.hidden = !text;
    }
    const paged = pdf || deck || book;
    const atStart = pdf ? this.page <= 1 : deck ? this.slide <= 1 : this.chapter <= 1;
    const atEnd = pdf
      ? this.page >= this.pageCount
      : deck
        ? this.slide >= this.slides.length
        : this.chapter >= this.chapters.length;
    if (this.prevBtn) {
      this.prevBtn.hidden = !paged;
      this.prevBtn.disabled = !paged || atStart;
    }
    if (this.nextBtn) {
      this.nextBtn.hidden = !paged;
      this.nextBtn.disabled = !paged || atEnd;
    }
    if (this.outline) this.outline.hidden = !book;
  }

  step(delta) {
    if (this.mode === 'pdf') {
      if (!this.pages.length) return;
      const target = Math.min(this.pageCount, Math.max(1, this.page + delta));
      const entry = this.pages[target - 1];
      if (!entry) return;
      this.page = target;
      this.updateNav();
      this.stage.scrollTop = entry.el.offsetTop - 12;
      return;
    }
    if (this.mode === 'deck') {
      this.showSlide(this.slide + delta);
      return;
    }
    if (this.mode === 'book') {
      this.showChapter(this.chapter + delta);
    }
  }

  // ---------------------------------------------------------------- Word

  async loadWord(path, seq) {
    const data = await api.doc(path);
    if (seq !== this.seq) return;
    this.mode = 'word';
    if (this.pdfHost) this.pdfHost.hidden = true;
    if (this.sheetView) this.sheetView.hidden = true;
    if (this.deckView) this.deckView.hidden = true;
    if (this.sheet) {
      this.sheet.hidden = false;
      this.sheet.className = 'doc-sheet';
    }
    this.setBadge(String(data.format || 'doc').toUpperCase());
    this.updateNav();
    this.setZoomEnabled(false);
    this.sheet.replaceChildren();
    this.renderWarnings(this.sheet, data.warnings);
    this.renderBlocks(this.sheet, Array.isArray(data.blocks) ? data.blocks : []);
    this.onChange?.();
  }

  // ---------------------------------------------------------------- spreadsheet

  async loadSheet(path, seq) {
    const data = await api.doc(path);
    if (seq !== this.seq) return;
    this.mode = 'sheet';
    this.sheets = Array.isArray(data.sheets) ? data.sheets : [];
    if (!this.sheets.length) throw new Error('工作簿中没有工作表');
    this.sheetIndex = 0;
    if (this.pdfHost) this.pdfHost.hidden = true;
    if (this.sheet) this.sheet.hidden = true;
    if (this.deckView) this.deckView.hidden = true;
    if (this.sheetView) this.sheetView.hidden = false;
    this.setBadge(String(data.format || 'xlsx').toUpperCase());
    this.setZoomEnabled(false);
    this.updateNav();
    this.renderSheetTabs();
    if (this.sheetNote) {
      const notes = Array.isArray(data.warnings) ? data.warnings.slice() : [];
      this.sheetNote.textContent = notes.join('；');
      this.sheetNote.hidden = !notes.length;
    }
    this.renderSheet(0);
    this.onChange?.();
  }

  renderSheetTabs() {
    if (!this.sheetTabs) return;
    this.sheetTabs.replaceChildren();
    this.sheetTabs.hidden = this.sheets.length < 2;
    this.sheets.forEach((sheet, index) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'sheet-tab' + (index === this.sheetIndex ? ' active' : '');
      button.textContent = sheet.name || `Sheet${index + 1}`;
      button.title = button.textContent;
      button.addEventListener('click', () => this.renderSheet(index));
      this.sheetTabs.append(button);
    });
  }

  renderSheet(index) {
    const sheet = this.sheets[index];
    if (!sheet) return;
    this.sheetIndex = index;
    this.renderSheetTabs();
    const rows = Array.isArray(sheet.rows) ? sheet.rows : [];
    const merges = Array.isArray(sheet.merges) ? sheet.merges : [];
    this.sheetMerges = merges;
    const covered = new Set();
    for (const [r1, c1, r2, c2] of merges) {
      for (let r = r1; r <= r2; r++) {
        for (let c = c1; c <= c2; c++) {
          if (r !== r1 || c !== c1) covered.add(`${r}:${c}`);
        }
      }
    }
    this.sheetCovered = covered;

    let cols = 1;
    for (const row of rows) cols = Math.max(cols, Array.isArray(row) ? row.length : 0);
    cols = Math.min(cols, 200);
    this.sheetRows = rows.length;
    this.sheetCols = cols;
    const freeze = Array.isArray(sheet.freeze) ? sheet.freeze : [0, 0];
    this.sheetFreezeRows = Math.min(Number(freeze[0]) || 0, rows.length);
    this.sheetFreezeCols = Math.min(Number(freeze[1]) || 0, cols);
    this.sheetColumns = Array.from({ length: cols }, (_, i) => columnName(i));
    this.sheetWidths = this.measureColumns(rows, cols, sheet);
    this.sheetLefts = [];
    let left = 52;
    for (let c = 0; c < cols; c++) {
      this.sheetLefts.push(left);
      left += this.sheetWidths[c];
    }

    const table = this.sheetGrid;
    table.replaceChildren();
    table.style.width = 52 + this.sheetWidths.reduce((sum, width) => sum + width, 0) + 'px';

    const colgroup = document.createElement('colgroup');
    const indexCol = document.createElement('col');
    indexCol.style.width = '52px';
    colgroup.append(indexCol);
    for (const width of this.sheetWidths) {
      const col = document.createElement('col');
      col.style.width = width + 'px';
      colgroup.append(col);
    }
    table.append(colgroup);

    const thead = document.createElement('thead');
    const headRow = document.createElement('tr');
    const corner = document.createElement('th');
    corner.className = 'sheet-corner';
    headRow.append(corner);
    for (let c = 0; c < this.sheetColumns.length; c++) {
      const th = document.createElement('th');
      th.className = 'sheet-col';
      th.textContent = this.sheetColumns[c];
      if (c < this.sheetFreezeCols) {
        th.classList.add('sheet-frozen-col');
        th.style.left = this.sheetLefts[c] + 'px';
      }
      headRow.append(th);
    }
    thead.append(headRow);
    table.append(thead);

    const tbody = document.createElement('tbody');
    tbody.id = 'sheetRows';
    table.append(tbody);
    this.sheetWindow = { start: -1, end: -1 };
    if (this.sheetBody) this.sheetBody.scrollTop = 0;
    if (this.sheetBody) this.sheetBody.scrollLeft = 0;
    if (rows.length <= SHEET_WINDOW * 2) {
      this.fillSheetRows(0, rows.length);
    } else {
      this.renderSheetWindow(0);
    }
    this.onChange?.();
  }

  measureColumns(rows, cols, sheet) {
    const declared = Array.isArray(sheet.cols) ? sheet.cols : [];
    const widths = [];
    for (let c = 0; c < cols; c++) {
      const given = Number(declared[c]) || 0;
      let longest = 6;
      const limit = Math.min(rows.length, 120);
      for (let r = 0; r < limit; r++) {
        const cell = rows[r] && rows[r][c];
        const text = cell && typeof cell === 'object' ? String(cell.v ?? '') : '';
        const length = [...text].reduce((sum, ch) => sum + (ch.charCodeAt(0) > 255 ? 2 : 1), 0);
        if (length > longest) longest = length;
      }
      const guessed = Math.min(320, Math.max(72, longest * 7 + 26));
      widths.push(given ? Math.min(600, Math.max(48, given)) : guessed);
    }
    return widths;
  }

  isDarkColor(hex) {
    const value = String(hex).replace('#', '');
    if (value.length !== 6) return false;
    const r = parseInt(value.slice(0, 2), 16);
    const g = parseInt(value.slice(2, 4), 16);
    const b = parseInt(value.slice(4, 6), 16);
    return (0.299 * r + 0.587 * g + 0.114 * b) < 150;
  }

  makeSheetCell(data, rowIndex, colIndex) {
    const td = document.createElement('td');
    const freezeRows = this.sheetFreezeRows || 0;
    const freezeCols = this.sheetFreezeCols || 0;
    if (rowIndex < freezeRows) {
      td.classList.add('sheet-frozen-row');
      td.style.top = 26 + rowIndex * ROW_H + 'px';
    }
    if (colIndex < freezeCols) {
      td.classList.add('sheet-frozen-col');
      td.style.left = (this.sheetLefts?.[colIndex] ?? 52) + 'px';
    }
    if (!data || typeof data !== 'object') {
      td.classList.add('sheet-empty');
      return td;
    }
    const text = String(data.v ?? '');
    td.textContent = text;
    if (data.bar && typeof data.bar === 'object') {
      const part = Math.max(0, Math.min(100, Number(data.bar.p) * 100 || 0));
      const color = typeof data.bar.c === 'string' ? data.bar.c : '#638EC6';
      td.style.background = `linear-gradient(to right, ${color} 0 ${part}%, transparent ${part}% 100%)`;
    }
    if (typeof data.bg === 'string' && data.bg) {
      td.style.background = data.bg;
      if (!data.fg && this.isDarkColor(data.bg)) td.style.color = '#fff';
    }
    if (typeof data.fg === 'string' && data.fg) td.style.color = data.fg;
    const formula = typeof data.f === 'string' ? data.f.trim() : '';
    if (formula) {
      td.classList.add('has-formula');
      td.title = `=${formula}` + (data.fs ? '（共享公式）' : '');
    } else {
      td.title = text.length > 80 ? text : '';
    }
    if (data.n) td.classList.add('is-number');
    if (data.b) td.classList.add('is-bold');
    if (data.a === 'center') td.classList.add('is-center');
    if (data.a === 'right') td.classList.add('is-right');
    if (data.cs) td.colSpan = Number(data.cs);
    if (data.rs) td.rowSpan = Number(data.rs);
    return td;
  }

  fillSheetRows(start, end) {
    const tbody = this.sheetGrid?.querySelector('tbody');
    if (!tbody) return;
    const rows = this.sheets[this.sheetIndex]?.rows || [];
    const covered = this.sheetCovered || new Set();
    tbody.replaceChildren();
    for (let r = start; r < end; r++) {
      const tr = document.createElement('tr');
      tr.style.height = ROW_H + 'px';
      const indexCell = document.createElement('th');
      indexCell.className = 'sheet-row-num';
      indexCell.textContent = String(r + 1);
      if (r < (this.sheetFreezeRows || 0)) {
        indexCell.style.top = 26 + r * ROW_H + 'px';
        indexCell.style.zIndex = '5';
      }
      tr.append(indexCell);
      const row = Array.isArray(rows[r]) ? rows[r] : [];
      for (let c = 0; c < this.sheetCols; c++) {
        if (covered.has(`${r + 1}:${c + 1}`)) continue;
        tr.append(this.makeSheetCell(row[c], r, c));
      }
      tbody.append(tr);
    }
    this.sheetWindow = { start, end };
  }

  renderSheetWindow(start) {
    const tbody = this.sheetGrid?.querySelector('tbody');
    if (!tbody) return;
    const total = this.sheetRows;
    const freezeRows = Math.min(this.sheetFreezeRows || 0, total);
    const from = Math.max(freezeRows, Math.min(total, start));
    const to = Math.min(total, from + SHEET_WINDOW);
    const rows = this.sheets[this.sheetIndex]?.rows || [];
    const covered = this.sheetCovered || new Set();
    const fragment = document.createDocumentFragment();
    const colspan = this.sheetCols + 1;

    const addRow = (r) => {
      const tr = document.createElement('tr');
      tr.style.height = ROW_H + 'px';
      const indexCell = document.createElement('th');
      indexCell.className = 'sheet-row-num';
      indexCell.textContent = String(r + 1);
      if (r < freezeRows) {
        indexCell.style.top = 26 + r * ROW_H + 'px';
        indexCell.style.zIndex = '5';
      }
      tr.append(indexCell);
      const row = Array.isArray(rows[r]) ? rows[r] : [];
      for (let c = 0; c < this.sheetCols; c++) {
        if (covered.has(`${r + 1}:${c + 1}`)) continue;
        tr.append(this.makeSheetCell(row[c], r, c));
      }
      fragment.append(tr);
    };

    for (let r = 0; r < freezeRows; r++) addRow(r);

    if (from > freezeRows) {
      const spacer = document.createElement('tr');
      spacer.className = 'sheet-spacer';
      const cell = document.createElement('td');
      cell.colSpan = colspan;
      cell.style.height = (from - freezeRows) * ROW_H + 'px';
      spacer.append(cell);
      fragment.append(spacer);
    }

    for (let r = from; r < to; r++) addRow(r);

    if (to < total) {
      const spacer = document.createElement('tr');
      spacer.className = 'sheet-spacer';
      const cell = document.createElement('td');
      cell.colSpan = colspan;
      cell.style.height = (total - to) * ROW_H + 'px';
      spacer.append(cell);
      fragment.append(spacer);
    }

    tbody.replaceChildren(fragment);
    this.sheetWindow = { start: from, end: to };
  }

  syncSheetWindow() {
    if (!this.sheetBody || this.sheetRows <= SHEET_WINDOW * 2) return;
    const top = this.sheetBody.scrollTop;
    const headHeight = 26;
    const first = (this.sheetFreezeRows || 0) + Math.max(0, Math.floor(Math.max(0, top - headHeight) / ROW_H));
    const { start, end } = this.sheetWindow;
    if (first < start + 2 || first > end - SHEET_WINDOW * 0.6) {
      this.renderSheetWindow(Math.max(0, first - SHEET_OVERSCAN));
    }
  }

  // ---------------------------------------------------------------- slides

  async loadDeck(path, seq) {
    const data = await api.doc(path);
    if (seq !== this.seq) return;
    this.mode = 'deck';
    this.slides = Array.isArray(data.slides) ? data.slides : [];
    if (!this.slides.length) throw new Error('演示文稿中没有幻灯片');
    this.slide = 1;
    if (this.pdfHost) this.pdfHost.hidden = true;
    if (this.sheet) this.sheet.hidden = true;
    if (this.sheetView) this.sheetView.hidden = true;
    if (this.deckView) this.deckView.hidden = false;
    this.setBadge('PPTX');
    this.setZoomEnabled(false);
    this.renderDeckRail();
    this.deckWarnings = Array.isArray(data.warnings) ? data.warnings : [];
    this.showSlide(1, { scrollTop: false });
    this.syncDeckNote();
    this.onChange?.();
  }

  syncDeckNote() {
    if (!this.deckNote) return;
    const slide = this.slides[this.slide - 1];
    const notes = slide && typeof slide.notes === 'string' ? slide.notes.trim() : '';
    const parts = [...(this.deckWarnings || [])];
    if (notes) parts.push(notes.startsWith('备注') ? notes : `备注：${notes}`);
    this.deckNote.textContent = parts.join('；');
    this.deckNote.hidden = !parts.length;
  }

  renderDeckRail() {
    if (!this.deckRail) return;
    this.deckRail.replaceChildren();
    this.slides.forEach((slide, index) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'deck-thumb' + (index === 0 ? ' active' : '');
      button.dataset.index = String(index + 1);
      const number = document.createElement('span');
      number.className = 'deck-thumb-num';
      number.textContent = String(slide.n || index + 1);
      const title = document.createElement('span');
      title.className = 'deck-thumb-title';
      title.textContent = slide.title || '（无标题）';
      button.append(number, title);
      button.addEventListener('click', () => this.showSlide(index + 1));
      this.deckRail.append(button);
    });
  }

  showSlide(number, { scrollTop = true } = {}) {
    const total = this.slides.length;
    if (!total) return;
    const index = Math.min(total, Math.max(1, number));
    this.slide = index;
    const slide = this.slides[index - 1];
    if (!this.deckSlide) return;
    this.deckSlide.replaceChildren();
    const blocks = Array.isArray(slide.blocks) ? slide.blocks : [];
    const laidOut = Number(slide.w) > 0 && Number(slide.h) > 0
      && blocks.length > 0
      && blocks.every((block) => Number.isFinite(Number(block.x)) && Number.isFinite(Number(block.y)));
    if (laidOut) {
      this.deckSlide.style.padding = '0';
      this.deckSlide.style.aspectRatio = `${Number(slide.w)} / ${Number(slide.h)}`;
      this.deckSlide.append(this.buildSlideCanvas(slide, blocks));
    } else {
      this.deckSlide.style.padding = '';
      this.deckSlide.style.aspectRatio = '';
      this.deckCanvas = null;
      const header = document.createElement('header');
      header.className = 'deck-head';
      const num = document.createElement('span');
      num.className = 'deck-num';
      num.textContent = String(index);
      const title = document.createElement('h2');
      title.className = 'deck-title';
      title.textContent = slide.title || '';
      header.append(num, title);
      this.deckSlide.append(header);
      this.renderBlocks(this.deckSlide, blocks.filter((block) => block.role !== 'title'));
    }
    const notes = typeof slide.notes === 'string' ? slide.notes.trim() : '';
    if (notes && !laidOut) {
      const aside = document.createElement('aside');
      aside.className = 'deck-note-block';
      const label = document.createElement('span');
      label.className = 'deck-note-label';
      label.textContent = '备注';
      const body = document.createElement('p');
      body.textContent = notes;
      aside.append(label, body);
      this.deckSlide.append(aside);
    }
    this.syncDeckNote();
    if (scrollTop) this.deckSlide.parentElement?.scrollTo(0, 0);
    for (const button of this.deckRail?.children || []) {
      button.classList.toggle('active', Number(button.dataset.index) === index);
    }
    const active = this.deckRail?.children[index - 1];
    if (active && scrollTop) active.scrollIntoView({ block: 'nearest' });
    this.updateNav();
    this.onChange?.();
  }

  // ---------------------------------------------------------------- epub

  async loadBook(path, seq) {
    const data = await api.doc(path);
    if (seq !== this.seq) return;
    this.mode = 'book';
    this.chapters = Array.isArray(data.chapters) ? data.chapters : [];
    if (!this.chapters.length) throw new Error('电子书没有可显示的正文');
    this.bookTitle = data.title || baseName(path);
    this.bookAuthor = data.author || '';
    this.chapter = 1;
    if (this.pdfHost) this.pdfHost.hidden = true;
    if (this.sheetView) this.sheetView.hidden = true;
    if (this.deckView) this.deckView.hidden = true;
    if (this.sheet) {
      this.sheet.hidden = false;
      this.sheet.className = 'doc-sheet book-sheet epub-doc';
    }
    this.setBadge('EPUB');
    this.setZoomEnabled(false);
    if (this.outline) {
      this.outline.replaceChildren();
      this.chapters.forEach((chapter, index) => {
        const option = document.createElement('option');
        option.value = String(index);
        option.textContent = chapter.title || `第 ${index + 1} 章`;
        this.outline.append(option);
      });
    }
    this.bookWarnings = Array.isArray(data.warnings) ? data.warnings : [];
    this.bookCss = typeof data.css === 'string' ? data.css : '';
    this.applyBookCss();
    this.showChapter(1);
    this.onChange?.();
  }

  applyBookCss() {
    document.getElementById('doc-epub-css')?.remove();
    if (!this.bookCss) return;
    const style = document.createElement('style');
    style.id = 'doc-epub-css';
    style.textContent = this.bookCss;
    document.head.append(style);
  }

  showChapter(number) {
    const total = this.chapters.length;
    if (!total) return;
    const index = Math.min(total, Math.max(1, number));
    this.chapter = index;
    const chapter = this.chapters[index - 1];
    if (!this.sheet) return;
    this.sheet.replaceChildren();
    if (index === 1) {
      const header = document.createElement('header');
      header.className = 'book-masthead';
      const title = document.createElement('h1');
      title.textContent = this.bookTitle;
      header.append(title);
      if (this.bookAuthor) {
        const author = document.createElement('p');
        author.className = 'book-author';
        author.textContent = this.bookAuthor;
        header.append(author);
      }
      this.sheet.append(header);
      this.renderWarnings(this.sheet, this.bookWarnings);
    }
    this.renderBlocks(this.sheet, Array.isArray(chapter.blocks) ? chapter.blocks : []);
    this.stage?.scrollTo(0, 0);
    if (this.outline) this.outline.value = String(index - 1);
    this.updateNav();
    this.onChange?.();
  }

  // ---------------------------------------------------------------- shared blocks

  renderWarnings(host, warnings) {
    if (!Array.isArray(warnings) || !warnings.length) return;
    const note = document.createElement('div');
    note.className = 'doc-note';
    note.textContent = warnings.join('；');
    host.append(note);
  }

  buildSlideCanvas(slide, blocks) {
    const wrap = document.createElement('div');
    wrap.className = 'deck-canvas-wrap';
    const canvas = document.createElement('div');
    canvas.className = 'deck-canvas';
    canvas.style.width = Number(slide.w) + 'px';
    canvas.style.height = Number(slide.h) + 'px';
    canvas.style.background = typeof slide.bg === 'string' && slide.bg ? slide.bg : '#fff';
    for (let i = 0; i < blocks.length;) {
      const first = blocks[i];
      const group = [first];
      let next = i + 1;
      while (first.s !== undefined && next < blocks.length && blocks[next].s === first.s) {
        group.push(blocks[next]);
        next++;
      }
      const shape = document.createElement('div');
      shape.className = 'deck-shape';
      shape.style.left = Number(first.x) + 'px';
      shape.style.top = Number(first.y) + 'px';
      shape.style.width = Math.max(0, Number(first.w) || 0) + 'px';
      shape.style.height = Math.max(0, Number(first.h) || 0) + 'px';
      if (typeof first.fill === 'string' && first.fill) shape.style.background = first.fill;
      for (const block of group) {
        if (block.t === 'img') {
          const img = document.createElement('img');
          img.src = block.src;
          img.loading = 'lazy';
          img.style.width = '100%';
          img.style.height = '100%';
          img.style.objectFit = 'contain';
          shape.append(img);
        } else if (block.t === 'table') {
          const table = this.renderTable(block);
          table.style.width = '100%';
          shape.append(table);
        } else {
          const para = document.createElement('p');
          para.className = block.role === 'title' ? 'deck-canvas-title' : 'deck-canvas-text';
          const level = Number(block.level) || 0;
          if (block.t === 'li') para.classList.add('deck-canvas-bullet');
          if (level > 0) para.style.marginLeft = level * 1.4 + 'em';
          const align = { ctr: 'center', r: 'right', just: 'justify' }[block.align];
          if (align) para.style.textAlign = align;
          this.renderRuns(para, block.runs, block.role === 'title' ? 40 : 18);
          shape.append(para);
        }
      }
      canvas.append(shape);
      i = next;
    }
    wrap.append(canvas);
    this.deckCanvas = { wrap, canvas, width: Number(slide.w), height: Number(slide.h) };
    requestAnimationFrame(() => this.layoutDeckCanvas());
    return wrap;
  }

  layoutDeckCanvas() {
    const state = this.deckCanvas;
    if (!state || !state.canvas.isConnected) return;
    const availableW = this.deckSlide.clientWidth;
    const availableH = this.deckSlide.clientHeight;
    if (!availableW) return;
    const k = Math.min(availableW / state.width, availableH > 0 ? availableH / state.height : Infinity);
    state.canvas.style.transform = `scale(${k})`;
    state.wrap.style.width = state.width * k + 'px';
    state.wrap.style.height = state.height * k + 'px';
    state.wrap.style.margin = '0 auto';
  }

  applyBookClass(node, block) {
    if (this.mode !== 'book' || typeof block.cls !== 'string') return;
    const tokens = block.cls.split(/\s+/).filter((token) => /^[A-Za-z][\w-]{0,40}$/.test(token));
    if (tokens.length) node.classList.add(...tokens.slice(0, 8));
  }

  renderBlocks(host, blocks) {    let list = null;
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue;
      if (block.t === 'li') {
        if (!list) {
          list = document.createElement('ul');
          list.className = 'doc-list';
          host.append(list);
        }
        const item = document.createElement('li');
        const level = Number(block.level) || 0;
        if (level > 0) item.style.marginLeft = `${Math.min(6, level) * 1.4}em`;
        this.applyBookClass(item, block);
        this.renderRuns(item, block.runs);
        list.append(item);
        continue;
      }
      list = null;
      switch (block.t) {
        case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6': {
          const heading = document.createElement(block.t);
          heading.className = `doc-${block.t}`;
          this.applyBookClass(heading, block);
          this.renderRuns(heading, block.runs);
          host.append(heading);
          break;
        }
        case 'table': {
          host.append(this.renderTable(block));
          break;
        }
        case 'img': {
          const figure = document.createElement('figure');
          figure.className = 'doc-figure';
          const img = document.createElement('img');
          img.src = block.src;
          img.loading = 'lazy';
          if (block.w) img.style.width = Math.min(Number(block.w), 1200) + 'px';
          figure.append(img);
          host.append(figure);
          break;
        }
        default: {
          const para = document.createElement('p');
          const align = block.align;
          if (align === 'center' || align === 'right') para.style.textAlign = align;
          this.applyBookClass(para, block);
          this.renderRuns(para, block.runs);
          host.append(para);
        }
      }
    }
  }

  renderRuns(host, runs, basePt = 0) {
    for (const run of Array.isArray(runs) ? runs : []) {
      if (!run || typeof run.text !== 'string' || !run.text) continue;
      let node = document.createElement('span');
      node.textContent = run.text;
      if (run.color) node.style.color = run.color;
      const size = Number(run.sz) || basePt;
      if (size) node.style.fontSize = size * 4 / 3 + 'px';
      if (run.rt) {
        const ruby = document.createElement('ruby');
        ruby.append(run.text);
        const rt = document.createElement('rt');
        rt.textContent = run.rt;
        ruby.append(rt);
        node = ruby;
      }
      const decorations = [];
      if (run.underline) decorations.push('underline');
      if (run.strike) decorations.push('line-through');
      if (decorations.length) node.style.textDecorationLine = decorations.join(' ');
      if (run.bold) node.style.fontWeight = '600';
      if (run.italic) node.style.fontStyle = 'italic';
      if (run.code) node.className = 'doc-code';
      if (run.href) {
        const link = document.createElement('a');
        link.href = run.href;
        link.target = '_blank';
        link.rel = 'noreferrer noopener';
        link.append(node);
        node = link;
      }
      host.append(node);
    }
  }

  renderTable(block) {
    const table = document.createElement('table');
    table.className = 'doc-table';
    for (const row of Array.isArray(block.rows) ? block.rows : []) {
      const tr = document.createElement('tr');
      if (row.header) tr.className = 'doc-thead';
      for (const cell of Array.isArray(row.cells) ? row.cells : []) {
        const td = document.createElement(row.header ? 'th' : 'td');
        td.textContent = String(cell ?? '');
        tr.append(td);
      }
      table.append(tr);
    }
    return table;
  }

  // ---------------------------------------------------------------- misc

  /** Called when the pane becomes visible again (tab switch, window resize). */
  applyView() {
    if (this.mode === 'pdf' && this.zoom === 1) this.relayout();
  }

  info() {
    return {
      mode: this.mode,
      page: this.page,
      pageCount: this.pageCount,
      slide: this.slide,
      slides: this.slides.length,
      chapter: this.chapter,
      chapters: this.chapters.length,
      sheetName: this.sheets[this.sheetIndex]?.name || '',
      sheets: this.sheets.length,
      rows: this.sheetRows,
      cols: this.sheetCols,
    };
  }

  dispose(tab) {
    if (this.tab && tab && this.tab !== tab) return;
    this.seq++;
    this.reset();
    this.tab = null;
  }
}

/** 0 -> A, 25 -> Z, 26 -> AA */
function columnName(index) {
  let name = '';
  let value = index;
  while (value >= 0) {
    name = String.fromCharCode(65 + (value % 26)) + name;
    value = Math.floor(value / 26) - 1;
  }
  return name;
}
