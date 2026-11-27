/** Image viewer tab: displays a picture and walks through its siblings. */

import { api, config } from './api.js';
import { toast, baseName, dirName, joinPath } from './ui.js';

export const IMAGE_EXTS = new Set([
  'png', 'apng', 'jpg', 'jpeg', 'jpe', 'gif', 'bmp', 'webp',
  'svg', 'ico', 'avif', 'tif', 'tiff',
]);

export function isImagePath(path) {
  const name = String(path || '').split(/[\\/]/).pop() || '';
  const dot = name.lastIndexOf('.');
  return dot > 0 && IMAGE_EXTS.has(name.slice(dot + 1).toLowerCase());
}

const isWin = config.platform === 'win32';
const keyOf = (p) => (isWin ? String(p || '').toLowerCase() : String(p || ''));
const samePath = (a, b) => !!a && !!b && keyOf(a) === keyOf(b);

export class ImageViewer {
  constructor({ onChange } = {}) {
    this.onChange = onChange;
    this.pane = document.getElementById('imagePane');
    this.stage = document.getElementById('imageStage');
    this.canvas = document.getElementById('imageCanvas');
    this.img = document.getElementById('imageEl');
    this.counter = document.getElementById('imgCounter');
    this.nameEl = document.getElementById('imgName');
    this.empty = document.getElementById('imageEmpty');
    this.prevBtn = document.getElementById('imgPrev');
    this.nextBtn = document.getElementById('imgNext');
    this.zoomInBtn = document.getElementById('imgZoomIn');
    this.zoomOutBtn = document.getElementById('imgZoomOut');
    this.fitBtn = document.getElementById('imgFit');

    this.tab = null;
    this.currentPath = '';
    this.list = [];
    this.listDir = '';
    this.index = -1;
    this.loadSeq = 0;
    this.objectUrl = null;
    this.zoomFactor = null; // null = fit to window
    this.panX = 0;
    this.panY = 0;

    this.prevBtn?.addEventListener('click', () => this.step(-1));
    this.nextBtn?.addEventListener('click', () => this.step(1));
    this.zoomInBtn?.addEventListener('click', () => this.zoom(1.25));
    this.zoomOutBtn?.addEventListener('click', () => this.zoom(0.8));
    this.fitBtn?.addEventListener('click', () => this.fit());

    this.img?.addEventListener('dblclick', () => {
      if (this.zoomFactor === null) this.zoomTo(1);
      else this.fit();
    });

    this.stage?.addEventListener('wheel', (e) => {
      if (!this.img?.getAttribute('src')) return;
      e.preventDefault();
      this.zoom(e.deltaY < 0 ? 1.15 : 1 / 1.15);
    }, { passive: false });

    this.initPan();
    this.updateZoomLabel();
  }

  initPan() {
    if (!this.stage) return;
    let dragging = false;
    let startX = 0;
    let startY = 0;
    let originX = 0;
    let originY = 0;

    this.stage.addEventListener('pointerdown', (e) => {
      if (this.zoomFactor === null || e.button !== 0 || !this.img.getAttribute('src')) return;
      dragging = true;
      startX = e.clientX;
      startY = e.clientY;
      originX = this.panX;
      originY = this.panY;
      this.stage.classList.add('panning');
      this.stage.setPointerCapture(e.pointerId);
    });
    this.stage.addEventListener('pointermove', (e) => {
      if (!dragging) return;
      this.panX = originX + e.clientX - startX;
      this.panY = originY + e.clientY - startY;
      this.applyView();
    });
    const stop = () => {
      if (!dragging) return;
      dragging = false;
      this.stage.classList.remove('panning');
    };
    this.stage.addEventListener('pointerup', stop);
    this.stage.addEventListener('pointercancel', stop);
    this.stage.addEventListener('lostpointercapture', stop);
  }

  show(tab) {
    this.tab = tab;
    if (this.pane) this.pane.hidden = false;
    this.load(tab.path || null, tab.blob || null);
  }

  async load(path, blob = null) {
    if (!path && !blob) return;
    const seq = ++this.loadSeq;
    this.currentPath = path || '';
    const label = blob ? (blob.name || this.tab?.name || '图片') : baseName(path);
    if (this.nameEl) this.nameEl.textContent = label;
    if (this.counter) this.counter.textContent = '加载中…';
    if (this.empty) this.empty.hidden = true;
    this.stage?.classList.add('loading');

    try {
      const source = blob || await api.imageBlob(path);
      if (seq !== this.loadSeq) return;
      if (this.objectUrl) URL.revokeObjectURL(this.objectUrl);
      this.objectUrl = URL.createObjectURL(source);
      this.img.src = this.objectUrl;
      this.img.alt = label;
      this.fit();
      await this.ensureList(path);
      if (seq !== this.loadSeq) return;
      this.updateNav();
    } catch (err) {
      if (seq !== this.loadSeq) return;
      this.img.removeAttribute('src');
      if (this.counter) this.counter.textContent = '';
      if (this.empty) {
        const text = this.empty.querySelector('.image-empty-text');
        if (text) text.textContent = `图片加载失败：${err.message}`;
        this.empty.hidden = false;
      }
      toast('图片加载失败：' + err.message, 'error', 4000);
    } finally {
      if (seq === this.loadSeq) this.stage?.classList.remove('loading');
    }
  }

  async ensureList(path) {
    if (!path) {
      this.list = [];
      this.listDir = '';
      return;
    }
    const dir = dirName(path);
    if (this.listDir === dir && this.list.length) return;
    this.listDir = dir;
    try {
      const data = await api.list(dir);
      const entries = Array.isArray(data.entries) ? data.entries : [];
      this.list = entries
        .filter((entry) => !entry.isDir && isImagePath(entry.path || entry.name))
        .map((entry) => entry.path || joinPath(dir, entry.name));
    } catch {
      this.list = [path];
    }
    if (!this.list.some((item) => samePath(item, path))) this.list.unshift(path);
  }

  updateNav() {
    this.index = this.list.findIndex((item) => samePath(item, this.currentPath));
    const total = Math.max(this.list.length, 1);
    if (this.counter) {
      this.counter.textContent = `${this.index >= 0 ? this.index + 1 : 1} / ${total}`;
    }
    const disabled = this.list.length < 2;
    if (this.prevBtn) this.prevBtn.disabled = disabled;
    if (this.nextBtn) this.nextBtn.disabled = disabled;
  }

  step(delta) {
    if (!this.currentPath || this.list.length < 2) return;
    const found = this.list.findIndex((item) => samePath(item, this.currentPath));
    const idx = found >= 0 ? found : 0;
    const nextIdx = (idx + delta + this.list.length) % this.list.length;
    const next = this.list[nextIdx];
    if (!next || samePath(next, this.currentPath)) return;
    if (this.tab) {
      this.tab.path = next;
      this.tab.name = baseName(next);
      this.onChange?.();
    }
    this.load(next);
  }

  zoom(factor) {
    const natural = this.img?.naturalWidth;
    if (!natural) return;
    if (this.zoomFactor === null) {
      this.zoomFactor = this.img.getBoundingClientRect().width / natural || 1;
    }
    this.zoomTo(this.zoomFactor * factor);
  }

  zoomTo(factor) {
    this.zoomFactor = Math.min(16, Math.max(0.05, factor));
    this.applyView();
  }

  fit() {
    this.zoomFactor = null;
    this.panX = 0;
    this.panY = 0;
    this.applyView();
  }

  applyView() {
    if (!this.img) return;
    if (this.zoomFactor === null) {
      this.img.style.maxWidth = '100%';
      this.img.style.maxHeight = '100%';
      this.img.style.width = '';
      this.img.style.height = '';
      this.img.style.transform = '';
    } else {
      const width = Math.max(1, Math.round((this.img.naturalWidth || 800) * this.zoomFactor));
      this.img.style.maxWidth = 'none';
      this.img.style.maxHeight = 'none';
      this.img.style.width = width + 'px';
      this.img.style.height = 'auto';
      this.img.style.transform = `translate(${this.panX}px, ${this.panY}px)`;
    }
    this.updateZoomLabel();
  }

  updateZoomLabel() {
    if (!this.fitBtn) return;
    const label = this.zoomFactor === null
      ? '适应窗口'
      : `${Math.round(this.zoomFactor * 100)}%`;
    this.fitBtn.title = `适应窗口 (0) · 当前 ${label}`;
  }

  dispose(tab) {
    if (this.tab && tab && this.tab !== tab) return;
    this.loadSeq++;
    if (this.objectUrl) {
      URL.revokeObjectURL(this.objectUrl);
      this.objectUrl = null;
    }
    if (this.img) this.img.removeAttribute('src');
    this.tab = null;
    this.list = [];
    this.listDir = '';
    this.index = -1;
    this.fit();
  }
}
