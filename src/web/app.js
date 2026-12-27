/* 书格 · 图书整理工作台 —— 全新布局，左侧竖向菜单 + 工作区 */
const $ = (s, root = document) => root.querySelector(s);
const $$ = (s, root = document) => Array.from(root.querySelectorAll(s));
const esc = (v) => String(v ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

const S = {
  config: null,
  batches: { organize: null, dedup: null },
  selected: new Set(),
  metaItems: [],
  page: 0,
  pageSize: 50,
  statusFilter: 'all',
  sort: 'status',
  ledger: [],
  resources: [],
  pollTimer: null,
};

async function api(path, method = 'GET', body) {
  const opt = { method, headers: {} };
  if (body !== undefined) {
    opt.headers['Content-Type'] = 'application/json';
    opt.body = JSON.stringify(body);
  }
  const r = await fetch(path, opt);
  let data = null;
  try { data = await r.json(); } catch { data = null; }
  if (!r.ok) throw new Error(data?.error || `请求失败（${r.status}）`);
  return data;
}

function toast(msg, isErr = false) {
  const el = $('#toast');
  el.textContent = msg;
  el.className = isErr ? 'toast err' : 'toast';
  clearTimeout(toast._t);
  toast._t = setTimeout(() => el.classList.add('hidden'), 4600);
}

function confirmRun(text, fn) {
  if (!window.confirm(text)) return;
  Promise.resolve().then(fn).catch(e => toast(e.message, true));
}

function setStatus(text, busy = false) {
  $('#task-status').textContent = text;
  $('#status-dot').classList.toggle('busy', busy);
}

function switchView(name) {
  $$('.nav-item').forEach(b => b.classList.toggle('active', b.dataset.view === name));
  $$('.view').forEach(v => v.classList.toggle('active', v.id === `view-${name}`));
  const labels = { organize: '核心工作 / 整理入库', dedup: '核心工作 / 内容去重', metadata: '核心工作 / 元数据清洗', ledger: '记录与配置 / 操作台账', settings: '记录与配置 / 设置' };
  $('#view-eyebrow').textContent = labels[name] || name;
  if (name === 'ledger') loadLedger().catch(e => toast(e.message, true));
  if (name === 'settings') renderSettings(S.config);
}

function currentRoot() { return $('#root-input').value.trim(); }

async function loadState() {
  const st = await api('/api/state');
  S.config = st.config;
  S.resources = st.resourceLinks || [];
  $('#root-input').value = st.config.root || '';
  $('#data-dir').textContent = `数据目录：${st.dataDir}`;
  $('#index-count').textContent = `书目索引 ${st.indexedCount}`;
  const c = st.config;
  $('#org-mode').value = c.settings.mode || 'metadata';
  $('#org-fast').checked = !!c.settings.fast;
  $('#org-online').checked = !!c.online_classify;
  $('#dedup-mode').value = c.dedup_mode || 'content';
  $('#dedup-threshold').value = Math.round((c.dedup_fuzzy_threshold || 0.85) * 100);
  $('#dedup-threshold-val').textContent = `${$('#dedup-threshold').value}%`;
  $('#dedup-isbn').checked = c.dedup_by_isbn !== false;
  $('#dedup-extended').checked = c.dedup_extended_guard !== false;
  $('#dedup-newest').checked = !!c.dedup_prefer_newest;
  renderSettings(c);
  const active = st.activeTasks || [];
  setStatus(active.length ? `后台任务 ${active.length}` : '就绪', active.length > 0);
}

function renderSettings(c) {
  if (!c) return;
  const s = c.settings;
  $('#settings-panel').innerHTML = `
    <div class="card"><div class="card-head"><h3>目录骨架</h3><span class="hint">整理输出默认落在来源磁盘根目录</span></div><div class="card-body">
      <div class="field"><label>默认藏书根目录</label><input id="cfg-root" value="${esc(c.root)}" placeholder="D:\\图书" /><small>整理入库、去重与元数据清洗的默认扫描位置</small></div>
      <div class="field-row">
        <div class="field"><label>藏书顶层目录名</label><input id="cfg-library" value="${esc(s.libraryTop)}" /></div>
        <div class="field"><label>归档目录名</label><input id="cfg-archive" value="${esc(s.archiveDir)}" /></div>
      </div>
      <div class="field-row">
        <div class="field"><label>回收子目录名</label><input id="cfg-recycle" value="${esc(s.recycleDir)}" /></div>
        <div class="field"><label>并行线程数（1–16）</label><input id="cfg-workers" type="number" min="1" max="16" value="${s.workers}" /></div>
      </div>
      <div class="field"><label class="switch"><input type="checkbox" id="cfg-diskroot" ${s.outputToDiskRoot ? 'checked' : ''} /> 输出到来源磁盘根目录</label></div>
      <div class="field"><label class="switch"><input type="checkbox" id="cfg-skiporg" ${s.skipOrganized ? 'checked' : ''} /> 下一轮跳过已整理目录（藏书 / 归档）</label></div>
    </div></div>
    <div class="card"><div class="card-head"><h3>命名模板（calibre 式占位符）</h3></div><div class="card-body">
      <div class="field"><label>目录模板</label><input id="cfg-dirtpl" value="${esc(s.dirTemplate)}" /><small>支持 {author} {series} {seriesIndex} {title} {year} {category} 等；默认留空类别时按中图法大类/小类集中归档</small></div>
      <div class="field"><label>文件名模板</label><input id="cfg-renametpl" value="${esc(s.renameTemplate)}" /><small>系统保留设备名、非法字符与超长路径会被自动处理，绝不覆盖已有文件</small></div>
      <div class="field"><label>广告与推广清洗正则（每行一条）</label><textarea id="cfg-patterns">${esc((s.cleanPatterns || []).join('\n'))}</textarea></div>
    </div></div>
    <div class="card"><div class="card-head"><h3>去重与联网核对</h3></div><div class="card-body">
      <div class="field-row">
        <div class="field"><label>默认去重引擎</label><select id="cfg-dedupmode">
          <option value="content" ${c.dedupMode === 'content' ? 'selected' : ''}>内容指纹（推荐）</option>
          <option value="smart" ${c.dedupMode === 'smart' ? 'selected' : ''}>智能相似度</option>
          <option value="stem" ${c.dedupMode === 'stem' ? 'selected' : ''}>同名严格校验</option>
        </select></div>
        <div class="field"><label>模糊相似度阈值</label><input id="cfg-threshold" type="number" min="0.7" max="0.98" step="0.01" value="${c.dedupFuzzyThreshold}" /></div>
      </div>
      <div class="field"><label class="switch"><input type="checkbox" id="cfg-extguard" ${c.dedupExtendedGuard ? 'checked' : ''} /> 增补版保护（体积/页数差异超 15% 自动拦截）</label></div>
      <div class="field"><label class="switch"><input type="checkbox" id="cfg-online" ${c.onlineClassify ? 'checked' : ''} /> 仅未分类项联网核对（Google Books → Open Library，每批上限 100 条）</label></div>
      <div class="field"><label>Google Books API Key（可选，留空即只用 Open Library）</label><input id="cfg-gkey" type="password" value="${esc(c.googleBooksKey || '')}" placeholder="留空不启用" /><small>仅本地保存于 config.json，请求通过请求头发送；不发送正文与绝对路径</small></div>
      <div class="field"><label>电子书扩展名（逗号分隔）</label><input id="cfg-exts" value="${esc((s.ebookExts || []).join(', '))}" /></div>
      <div class="field"><label>去重保留优先级（逗号分隔）</label><input id="cfg-priority" value="${esc((s.extPriority || []).join(', '))}" /></div>
      <div class="field"><button class="btn btn-danger btn-sm" id="btn-reset-index">重建书目指纹索引</button><small>清空 SQLite 中的正文指纹缓存，下次去重会重新提取；不改动任何源文件</small></div>
    </div></div>
    <div class="card"><div class="card-head"><h3>正规书目入口</h3></div><div class="card-body">
      ${S.resources.map(r => `<div class="field"><a href="${esc(r.url)}" target="_blank" rel="noopener">${esc(r.name)}</a><small>${esc(r.note)} · ${esc(r.url)}</small></div>`).join('')}
    </div></div>`;
  $('#btn-reset-index').onclick = () => confirmRun('清空内容指纹索引缓存？不会改动任何源文件。', async () => {
    await api('/api/index/reset', 'POST');
    await loadState();
    toast('书目指纹索引已清空');
  });
}

async function saveSettings() {
  try {
    const c = structuredClone(S.config);
    c.root = $('#cfg-root').value.trim() || currentRoot();
    c.settings.libraryTop = $('#cfg-library').value.trim();
    c.settings.archiveDir = $('#cfg-archive').value.trim();
    c.settings.recycleDir = $('#cfg-recycle').value.trim();
    c.settings.workers = Number($('#cfg-workers').value);
    c.settings.outputToDiskRoot = $('#cfg-diskroot').checked;
    c.settings.skipOrganized = $('#cfg-skiporg').checked;
    c.settings.dirTemplate = $('#cfg-dirtpl').value.trim();
    c.settings.renameTemplate = $('#cfg-renametpl').value.trim();
    c.settings.cleanPatterns = $('#cfg-patterns').value.split('\n').map(x => x.trim()).filter(Boolean);
    c.settings.ebookExts = $('#cfg-exts').value.split(',').map(x => x.trim()).filter(Boolean);
    c.settings.extPriority = $('#cfg-priority').value.split(',').map(x => x.trim()).filter(Boolean);
    c.dedupMode = $('#cfg-dedupmode').value;
    c.dedupFuzzyThreshold = Number($('#cfg-threshold').value);
    c.dedupExtendedGuard = $('#cfg-extguard').checked;
    c.onlineClassify = $('#cfg-online').checked;
    c.googleBooksKey = $('#cfg-gkey').value.trim();
    const saved = await api('/api/config', 'PUT', c);
    await loadState();
    toast('设置已保存');
    return saved;
  } catch (e) { toast(e.message, true); throw e; }
}

async function startPlan(kind) {
  try {
    const root = currentRoot();
    if (!root) { toast('请先填写藏书根目录', true); return; }
    const body = { kind, root };
    if (kind === 'organize') {
      body.granularity = $('#org-granularity').value;
      body.mode = $('#org-mode').value;
      body.fast = $('#org-fast').checked;
      body.online_classify = $('#org-online').checked;
    } else {
      body.mode = $('#dedup-mode').value;
      body.by_isbn = $('#dedup-isbn').checked;
      body.by_mtime = $('#dedup-newest').checked;
      S.config.dedup_fuzzy_threshold = Number($('#dedup-threshold').value) / 100;
      S.config.dedup_extended_guard = $('#dedup-extended').checked;
      S.config.dedup_prefer_newest = $('#dedup-newest').checked;
      S.config.dedup_by_isbn = $('#dedup-isbn').checked;
      await api('/api/config', 'PUT', S.config);
    }
    setStatus('正在扫描预演…', true);
    const placeholder = await api('/api/plan', 'POST', body);
    S.batches[kind] = placeholder;
    S.selected.clear();
    S.page = 0;
    renderBatch(kind);
    pollBatch(kind, placeholder.id);
  } catch (e) { toast(e.message, true); setStatus('就绪'); }
}

function pollBatch(kind, id) {
  clearInterval(S.pollTimer);
  S.pollTimer = setInterval(async () => {
    try {
      const b = await api(`/api/batch/${encodeURIComponent(id)}`);
      S.batches[kind] = b;
      renderBatch(kind);
      if (!['planning', 'running'].includes(b.status)) {
        clearInterval(S.pollTimer);
        setStatus('就绪');
        $('#index-count').textContent = `书目索引 ${(await api('/api/state')).indexedCount}`;
        toast(`${kind === 'organize' ? '整理' : '去重'}预演完成：共 ${b.summary.total} 项，待执行 ${b.summary.pending} 项`);
      }
    } catch (e) { clearInterval(S.pollTimer); setStatus('就绪'); toast(e.message, true); }
  }, 750);
}

function statusText(s) {
  return ({ planning: '正在扫描', preview: '预演待执行', running: '执行中', executed: '已执行',
    interrupted: '已中断', failed: '失败', rollback: '撤销中', pending: '待执行',
    applying: '执行中', done: '已完成', blocked: '已拦截', undone: '已撤销', conflict: '冲突' })[s] || s;
}

function badge(s) { return `<span class="badge ${esc(s)}">${esc(statusText(s))}</span>`; }

function summaryCards(b) {
  const s = b.summary;
  return `<div class="stats">
    <div class="stat"><div class="num">${s.total}</div><div class="lbl">明细总数</div></div>
    <div class="stat ok"><div class="num">${s.done}</div><div class="lbl">已完成</div></div>
    <div class="stat"><div class="num">${s.pending}</div><div class="lbl">待执行</div></div>
    <div class="stat bad"><div class="num">${s.failed}</div><div class="lbl">失败 / 冲突</div></div>
    <div class="stat warn"><div class="num">${s.blocked}</div><div class="lbl">已拦截</div></div>
  </div>`;
}

function renderBatch(kind, containerId = null, readonly = false) {
  const b = S.batches[kind];
  const host = $(containerId || `#${kind}-panel`);
  if (!host) return;
  if (!b) {
    host.innerHTML = `<div class="empty"><div class="icon">▤</div><h3>还没有扫描计划</h3><p>点击上方「扫描预演」，先查看分类去向 / 重复证据，确认后再执行。任何执行都可通过台账撤销。</p></div>`;
    return;
  }
  const s = b.summary;
  const done = s.done + s.failed + s.blocked;
  const pct = s.total ? Math.round(done / s.total * 100) : 0;
  const busy = ['planning', 'running'].includes(b.status);
  host.innerHTML = `
    <div class="card"><div class="card-body">
      ${summaryCards(b)}
      <div class="batch-bar">
        ${badge(b.status)}
        <span class="hint" style="margin-left:0">批次 ${esc(b.id.slice(0, 8))} · 根目录 ${esc(b.root)} · 进度 ${pct}%</span>
        ${b.status === 'preview' && !readonly ? `<button class="btn btn-primary btn-sm" data-act="apply-all" ${busy ? 'disabled' : ''}>执行全部待执行（${s.pending}）</button>` : ''}
        ${b.status === 'preview' && !readonly ? `<button class="btn btn-sm" data-act="apply-page" ${busy ? 'disabled' : ''}>执行本页待执行</button>` : ''}
        ${['executed', 'failed', 'interrupted'].includes(b.status) && !readonly ? `<button class="btn btn-sm" data-act="retry">续跑待执行（${s.pending}）</button>` : ''}
        ${b.canUndo && !readonly ? `<button class="btn btn-danger btn-sm" data-act="undo">撤销本批次</button>` : ''}
        ${busy && !readonly ? `<button class="btn btn-sm" data-act="pause">暂停</button><button class="btn btn-danger btn-sm" data-act="cancel">中断</button>` : ''}
        <a class="btn btn-ghost btn-sm" href="/api/export/${encodeURIComponent(b.id)}">导出 CSV</a>
      </div>
      <div class="progress"><i style="width:${pct}%"></i></div>
      ${b.warning ? `<div class="notice" style="margin-top:12px">${esc(b.warning)}</div>` : ''}
      ${b.error ? `<div class="err-box" style="margin-top:12px">${esc(b.error)}</div>` : ''}
    </div></div>
    <div id="sel-bar-${kind}"></div>
    <div class="card">
      <div class="card-head">
        <h3>预演明细</h3>
        <div style="display:flex;gap:10px;flex-wrap:wrap">
          <select id="f-status-${kind}" class="mini-sel">
            <option value="all">全部状态</option><option value="pending">待执行</option><option value="done">已完成</option>
            <option value="failed,failed">失败</option><option value="blocked">已拦截</option>
          </select>
          <select id="sort-${kind}" class="mini-sel">
            <option value="status">按状态（问题优先）</option><option value="name">按名称</option><option value="dst">按去向</option><option value="reason">按判定依据</option>
          </select>
          <select id="ps-${kind}" class="mini-sel"><option>50</option><option>100</option><option>300</option><option>500</option></select>
        </div>
      </div>
      <div class="table-wrap" id="table-${kind}"></div>
      <div class="pager" id="pager-${kind}"></div>
    </div>`;
  $(`#f-status-${kind}`).value = S.statusFilter;
  $(`#sort-${kind}`).value = S.sort;
  $(`#ps-${kind}`).value = String(S.pageSize);
  const bind = (act, fn) => host.querySelectorAll(`[data-act="${act}"]`).forEach(el => el.onclick = fn);
  bind('apply-all', () => confirmRun(`确认执行本批全部 ${s.pending} 项待执行计划？源文件将按明细移动，可在操作台账撤销。`, () => applyBatch(kind, 'apply', null)));
  bind('apply-page', () => confirmRun('确认只执行当前页的待执行项？其余条目保持待执行。', () => applyBatch(kind, 'apply', pageIndices(kind, 'pending'))));
  bind('retry', () => confirmRun(`确认续跑 ${s.pending} 项待执行 / 失败项？已完成的条目不会重复处理。`, () => applyBatch(kind, 'retry', null)));
  bind('undo', () => confirmRun('确认逆序撤销本批次已移动的文件？将尽量恢复原文件名与原位置。', () => applyBatch(kind, 'undo', null)));
  bind('pause', async () => { toast(await api(`/api/batch/${encodeURIComponent(b.id)}/signal`, 'POST', { action: 'pause' })).message); });
  bind('cancel', () => confirmRun('中断当前任务？未处理条目将保持待执行。', async () => {
    toast((await api(`/api/batch/${encodeURIComponent(b.id)}/signal`, 'POST', { action: 'cancel' })).message);
  }));
  ['f-status', 'sort', 'ps'].forEach(k => {
    $(`#${k}-${kind}`).onchange = (e) => {
      if (k === 'ps') S.pageSize = Number(e.target.value);
      else if (k === 'sort') S.sort = e.target.value;
      else S.statusFilter = e.target.value;
      S.page = 0;
      renderItems(kind, readonly);
    };
  });
  renderItems(kind, readonly);
}

const severity = { failed: 0, conflict: 0, blocked: 1, pending: 2, applying: 3, done: 4, undone: 5 };

function filteredItems(b) {
  let list = b.items.map((it, idx) => ({ ...it, _idx: idx }));
  if (S.statusFilter !== 'all') {
    const allowed = S.statusFilter.split(',');
    list = list.filter(i => allowed.includes(i.status));
  }
  list.sort((a, b2) => {
    if (S.sort === 'status') return (severity[a.status] ?? 9) - (severity[b2.status] ?? 9) || a.name.localeCompare(b2.name, 'zh-CN');
    if (S.sort === 'name') return a.name.localeCompare(b2.name, 'zh-CN');
    if (S.sort === 'dst') return a.dst.localeCompare(b2.dst, 'zh-CN');
    return a.reason.localeCompare(b2.reason, 'zh-CN');
  });
  return list;
}

function pageIndices(kind, status) {
  const b = S.batches[kind];
  if (!b) return [];
  const rows = filteredItems(b);
  const start = S.page * S.pageSize;
  return rows.slice(start, start + S.pageSize).filter(i => !status || i.status === status).map(i => i._idx);
}

function renderItems(kind, readonly) {
  const b = S.batches[kind];
  const rows = filteredItems(b);
  const totalPages = Math.max(1, Math.ceil(rows.length / S.pageSize));
  if (S.page >= totalPages) S.page = totalPages - 1;
  const slice = rows.slice(S.page * S.pageSize, (S.page + 1) * S.pageSize);
  const selectable = ['preview'].includes(b.status) && !readonly;
  $('#table-' + kind).innerHTML = `<table><thead><tr>
    ${selectable ? '<th style="width:32px"><input type="checkbox" id="check-page-' + kind + '"></th>' : ''}
    <th style="width:88px">状态</th><th style="width:210px">名称</th><th>原路径</th><th>去向</th><th>判定依据 / 错误</th>
    ${!readonly ? '<th style="width:130px">操作</th>' : ''}</tr></thead><tbody>
    ${slice.length ? slice.map(i => `<tr data-idx="${i._idx}">
      ${selectable ? `<td><input type="checkbox" class="row-check" data-idx="${i._idx}" ${S.selected.has(i._idx) ? 'checked' : ''}></td>` : ''}
      <td>${badge(i.status)}</td>
      <td title="${esc(i.name)}">${esc(i.name)}</td>
      <td class="path">${esc(i.src)}</td>
      <td class="path">${esc(i.dst)}</td>
      <td class="reason">${i.reason ? `<div class="${i.reason.includes('相同') || i.reason.includes('重复') ? 'reason-hl' : ''}">${esc(i.reason)}</div>` : ''}${i.warning ? `<div style="color:var(--warn)">${esc(i.warning)}</div>` : ''}${i.error ? `<div style="color:var(--danger)">${esc(i.error)}</div>` : ''}</td>
      ${!readonly ? `<td><div class="row-actions">
        ${['pending', 'failed', 'blocked', 'conflict'].includes(i.status) ? `<button class="link-btn" data-row-act="edit" data-idx="${i._idx}">改目标</button>` : ''}
        ${kind === 'organize' && ['pending', 'failed', 'blocked'].includes(i.status) ? `<button class="link-btn" data-row-act="meta" data-idx="${i._idx}">改元数据</button>` : ''}
        ${kind === 'organize' && i.meta && i.status === 'pending' ? `<button class="link-btn" data-row-act="writeback" data-idx="${i._idx}">回写</button>` : ''}
      </div></td>` : ''}
    </tr>`).join('') : `<tr><td colspan="7" class="empty">当前筛选下没有明细</td></tr>`}
    </tbody></table>`;

  $('#pager-' + kind).innerHTML = `
    <span>共 ${rows.length} 项 · 第 ${S.page + 1} / ${totalPages} 页</span>
    <button class="btn btn-sm" data-p="first">首页</button><button class="btn btn-sm" data-p="prev">上一页</button>
    <span>跳至 <input type="number" id="jump-${kind}" min="1" max="${totalPages}" value="${S.page + 1}"> 页</span>
    <button class="btn btn-sm" data-p="next">下一页</button><button class="btn btn-sm" data-p="last">末页</button>`;
  $('#pager-' + kind).querySelectorAll('[data-p]').forEach(btn => btn.onclick = () => {
    const p = btn.dataset.p;
    S.page = p === 'first' ? 0 : p === 'prev' ? Math.max(0, S.page - 1) : p === 'next' ? Math.min(totalPages - 1, S.page + 1) : totalPages - 1;
    renderItems(kind, readonly);
  });
  $(`#jump-${kind}`).onchange = e => { S.page = Math.max(0, Math.min(totalPages - 1, Number(e.target.value) - 1)); renderItems(kind, readonly); };

  if (selectable) {
    const pageAll = $('#check-page-' + kind);
    pageAll.onchange = () => {
      slice.forEach(i => pageAll.checked ? S.selected.add(i._idx) : S.selected.delete(i._idx));
      renderItems(kind, readonly);
    };
    $$('.row-check', $('#table-' + kind)).forEach(cb => cb.onchange = () => {
      const idx = Number(cb.dataset.idx);
      cb.checked ? S.selected.add(idx) : S.selected.delete(idx);
      renderSelectionBar(kind, readonly);
    });
  }
  $$('[data-row-act]', $('#table-' + kind)).forEach(btn => btn.onclick = () => {
    const idx = Number(btn.dataset.idx);
    const act = btn.dataset.rowAct;
    if (act === 'edit') editTargetModal(kind, idx, readonly);
    else if (act === 'meta') editMetaModal(kind, idx, readonly);
    else if (act === 'writeback') writebackModal(b.items[idx], kind, idx, readonly);
  });
  renderSelectionBar(kind, readonly);
}

function renderSelectionBar(kind, readonly) {
  const host = $(`#sel-bar-${kind}`);
  if (!host || readonly || S.batches[kind]?.status !== 'preview') { if (host) host.innerHTML = ''; return; }
  const n = S.selected.size;
  if (!n) { host.innerHTML = ''; return; }
  host.innerHTML = `<div class="selection-bar">已勾选 <b>${n}</b> 项
    <button class="btn btn-primary btn-sm" id="sel-apply">执行所选</button>
    <button class="btn btn-sm" id="sel-reclassify">重新识别所选</button>
    <button class="btn btn-danger btn-sm" id="sel-remove">从本批次剔除</button>
    <button class="btn btn-ghost btn-sm" id="sel-clear">清空选择</button>
    <span class="hint" style="margin-left:auto">剔除只改计划，不删除源文件</span></div>`;
  $('#sel-apply').onclick = () => confirmRun(`确认只执行勾选的 ${n} 项？其余保持待执行。`, () => applyBatch(kind, 'apply', [...S.selected]));
  $('#sel-remove').onclick = () => confirmRun(`从预演计划剔除 ${n} 项？不会改动源文件。`, async () => {
    S.batches[kind] = await api(`/api/batch/${encodeURIComponent(S.batches[kind].id)}/remove`, 'POST', { indices: [...S.selected] });
    S.selected.clear(); renderBatch(kind); toast('已剔除所选明细');
  });
  $('#sel-clear').onclick = () => { S.selected.clear(); renderItems(kind, readonly); };
  $('#sel-reclassify').onclick = () => confirmRun(`重新识别所选 ${n} 项？仅重算未执行项的元数据与目标，不移动文件；联网核对最多 100 条。`, async () => {
    S.batches[kind] = await api(`/api/batch/${encodeURIComponent(S.batches[kind].id)}/reclassify`, 'POST', { indices: [...S.selected] });
    renderBatch(kind); toast('已重新识别所选明细');
  });
}

async function applyBatch(kind, action, indices) {
  const b = S.batches[kind];
  setStatus('正在执行…', true);
  try {
    const result = await api(`/api/batch/${encodeURIComponent(b.id)}/apply`, 'POST', { action, indices });
    S.batches[kind] = result;
    S.selected.clear();
    renderBatch(kind);
    pollBatch(kind, b.id);
  } catch (e) { toast(e.message, true); setStatus('就绪'); }
}

function openModal(title, html) {
  $('#modal-title').textContent = title;
  $('#modal-body').innerHTML = html;
  $('#modal').classList.remove('hidden');
}
function closeModal() { $('#modal').classList.add('hidden'); }

function editTargetModal(kind, idx, readonly) {
  const b = S.batches[kind], item = b.items[idx];
  openModal('修改目标位置', `
    <div class="field"><label>目标目录（绝对路径）</label><input id="m-dir" value="${esc(item.dst.slice(0, item.dst.lastIndexOf('\\') > 0 ? item.dst.lastIndexOf('\\') : item.dst.lastIndexOf('/')))}"></div>
    <div class="field"><label>目标文件名</label><input id="m-name" value="${esc(item.name)}"></div>
    <div class="notice">修改后该条回到「待执行」，不会移动任何文件；执行时仍保证不覆盖。</div>
    <div style="display:flex;gap:8px;justify-content:flex-end"><button class="btn" id="m-cancel">取消</button><button class="btn btn-primary" id="m-save">保存目标</button></div>`);
  $('#m-cancel').onclick = closeModal;
  $('#m-save').onclick = async () => {
    try {
      S.batches[kind] = await api(`/api/batch/${encodeURIComponent(b.id)}/items`, 'POST', {
        index: idx, dir: $('#m-dir').value.trim(), name: $('#m-name').value.trim()
      });
      closeModal(); renderBatch(kind, null, readonly); toast('目标已更新，状态回到待执行');
    } catch (e) { toast(e.message, true); }
  };
}

function editMetaModal(kind, idx, readonly) {
  const b = S.batches[kind], item = b.items[idx];
  const m = item.meta || {};
  openModal('修改识别元数据', `
    <div class="field-row">
      <div class="field"><label>书名</label><input id="m-title" value="${esc(m.title || '')}"></div>
      <div class="field"><label>作者</label><input id="m-author" value="${esc(m.author || '')}"></div>
    </div>
    <div class="field-row">
      <div class="field"><label>系列</label><input id="m-series" value="${esc(m.series || '')}"></div>
      <div class="field"><label>册号</label><input id="m-idx" value="${esc(m.seriesIndex || '')}"></div>
    </div>
    <div class="field-row">
      <div class="field"><label>出版社</label><input id="m-pub" value="${esc(m.publisher || '')}"></div>
      <div class="field"><label>出版年</label><input id="m-year" value="${esc(m.year || '')}"></div>
    </div>
    <div class="field-row">
      <div class="field"><label>ISBN</label><input id="m-isbn" value="${esc(m.isbn || '')}"></div>
      <div class="field"><label>译者</label><input id="m-trans" value="${esc(m.translator || '')}"></div>
    </div>
    <div class="field"><label>主题（逗号分隔）</label><input id="m-subj" value="${esc((m.subjects || []).join(', '))}"></div>
    <div class="notice">仅调整本条整理计划的识别结果并按当前模板重算目标，不修改源文件本身。要把字段写入 EPUB 文件请用「回写元数据」。</div>
    <div style="display:flex;gap:8px;justify-content:flex-end"><button class="btn" id="m-cancel">取消</button><button class="btn btn-primary" id="m-save">保存并重算目标</button></div>`);
  $('#m-cancel').onclick = closeModal;
  $('#m-save').onclick = async () => {
    try {
      const meta = { ...m,
        title: $('#m-title').value.trim(), author: $('#m-author').value.trim(),
        series: $('#m-series').value.trim(), seriesIndex: $('#m-idx').value.trim(),
        publisher: $('#m-pub').value.trim(), year: $('#m-year').value.trim(),
        isbn: $('#m-isbn').value.trim(), translator: $('#m-trans').value.trim(),
        subjects: $('#m-subj').value.split(',').map(x => x.trim()).filter(Boolean),
      };
      S.batches[kind] = await api(`/api/batch/${encodeURIComponent(b.id)}/items`, 'POST', { index: idx, meta });
      closeModal(); renderBatch(kind, null, readonly); toast('元数据已更新，目标已重算');
    } catch (e) { toast(e.message, true); }
  };
}

async function writebackModal(item, kind, idx, readonly) {
  try {
    const meta = item.meta || {};
    const preview = await api('/api/metadata/preview', 'POST', { path: item.src, meta });
    const fields = preview.fields || [];
    openModal('EPUB 元数据回写预览', `
      <div class="notice">默认<strong>只补空字段</strong>。勾选「覆盖」才会改写已有值；确认前会自动备份原文件到数据目录并做指纹校验，同目录临时文件原子替换，正文 / 封面 / 样式 / 其他 ZIP 条目保持不变。</div>
      <div class="table-wrap"><table><thead><tr><th>字段</th><th>当前值</th><th>写入值（可编辑）</th><th>处理</th><th>覆盖已有</th></tr></thead><tbody>
        ${fields.map((f, i) => `<tr data-f="${esc(f.key)}">
          <td>${esc(f.label || f.key)}</td>
          <td class="reason">${esc(f.current || '（空）')}</td>
          <td><input class="wb-val" data-i="${i}" value="${esc(f.proposed || '')}"></td>
          <td>${f.willWrite ? '<span class="badge done">写入</span>' : '<span class="badge pending">保留</span>'}</td>
          <td>${f.current ? `<input type="checkbox" class="wb-over" data-key="${esc(f.key)}">` : '—'}</td>
        </tr>`).join('')}
      </tbody></table></div>
      ${fields.length ? '' : '<div class="empty">没有可补写的字段</div>'}
      <div style="display:flex;gap:8px;justify-content:flex-end;margin-top:14px"><button class="btn" id="wb-cancel">取消</button><button class="btn btn-primary" id="wb-apply" ${fields.length ? '' : 'disabled'}>确认回写</button></div>`);
    $('#wb-cancel').onclick = closeModal;
    $('#wb-apply').onclick = async () => {
      try {
        const merged = { ...meta };
        const overwrite = [];
        $$('.wb-val', $('#modal-body')).forEach(inp => {
          const key = inp.closest('tr').dataset.f;
          if (!key || !inp.value.trim()) return;
          merged[key] = key === 'subjects'
            ? inp.value.split(',').map(x => x.trim()).filter(Boolean)
            : inp.value.trim();
        });
        $$('.wb-over:checked', $('#modal-body')).forEach(cb => overwrite.push(cb.dataset.key));
        const res = await api('/api/metadata/apply', 'POST', {
          path: item.src, meta: merged, fingerprint: preview.fingerprint,
          overwrite, batchId: kind ? S.batches[kind]?.id : null, itemIndex: kind ? idx : null
        });
        closeModal();
        toast(`已写入 ${res.written?.length || 0} 个字段。备份：${res.backupPath || '见数据目录 book-metadata-backups'}`);
        if (kind && S.batches[kind]) await refreshCurrentBatch(kind);
      } catch (e) { toast(e.message, true); }
    };
  } catch (e) { toast(e.message, true); }
}

async function refreshCurrentBatch(kind) {
  const b = S.batches[kind];
  if (!b) return;
  S.batches[kind] = await api(`/api/batch/${encodeURIComponent(b.id)}`);
  renderBatch(kind);
}

/* ---------------- 元数据清洗工作台 ---------------- */
async function scanMetadata() {
  try {
    const root = currentRoot();
    if (!root) { toast('请先填写根目录', true); return; }
    setStatus('正在读取元数据…', true);
    S.metaItems = await api(`/api/metadata/scan?root=${encodeURIComponent(root)}&limit=1000`);
    setStatus('就绪');
    renderMetadata();
  } catch (e) { toast(e.message, true); setStatus('就绪'); }
}

function renderMetadata() {
  const host = $('#metadata-panel');
  const q = $('#meta-filter').value.trim().toLowerCase();
  const onlyDirty = $('#meta-only-dirty').checked;
  let list = S.metaItems.filter(i => (!onlyDirty || i.needsCleaning) &&
    (!q || (i.name + i.title + i.author + i.reason).toLowerCase().includes(q)));
  $('#meta-summary').textContent = `共 ${S.metaItems.length} 项，需清洗 ${S.metaItems.filter(i => i.needsCleaning).length} 项，当前显示 ${list.length} 项`;
  if (!S.metaItems.length) {
    host.innerHTML = `<div class="empty"><div class="icon">✎</div><h3>尚未扫描元数据</h3><p>点击「扫描元数据」查看每本书的识别字段、清洗建议与落盘名差异。</p></div>`;
    return;
  }
  host.innerHTML = `<div class="card"><div class="card-head"><h3>元数据清单</h3><span class="hint">点击「详情」可编辑字段、核对书目或回写 EPUB</span></div>
    <div class="table-wrap"><table><thead><tr><th>状态</th><th>原文件名</th><th>清洗后落盘名</th><th>书名 / 作者</th><th>分类</th><th>清洗原因</th><th>操作</th></tr></thead><tbody>
    ${list.slice(0, 400).map((i, n) => `<tr>
      <td>${i.needs_cleaning ? '<span class="badge blocked">需清洗</span>' : '<span class="badge done">干净</span>'}</td>
      <td class="path">${esc(i.name)}</td>
      <td class="path"><span class="diff-new">${esc(i.cleaned_name)}</span></td>
      <td>${esc(i.title || '—')}<div class="reason">${esc(i.author || '未知作者')}</div></td>
      <td>${esc(i.category)} / ${esc(i.subcategory)}</td>
      <td class="reason">${esc(i.reason || '—')}</td>
      <td><button class="link-btn" data-meta-idx="${S.metaItems.indexOf(i)}">详情</button></td>
    </tr>`).join('')}
    </tbody></table></div>${list.length > 400 ? `<div class="pager">仅显示前 400 项，可用筛选缩小范围</div>` : ''}</div>`;
  $$('[data-meta-idx]', host).forEach(btn => btn.onclick = () => metaDetailModal(S.metaItems[Number(btn.dataset.metaIdx)]));
}

function metaDetailModal(item) {
  const m = {
    title: item.title, author: item.author, series: item.series, year: item.year,
    publisher: item.publisher, isbn: item.isbn, subjects: item.subjects,
    translator: '', source: item.source,
  };
  openModal('元数据详情与清洗', `
    <div class="kv" style="margin-bottom:14px">
      <div class="k">文件路径</div><div class="v">${esc(item.path)}</div>
      <div class="k">识别来源</div><div class="v">${esc(item.source)}</div>
      <div class="k">分类</div><div class="v">${esc(item.category)} / ${esc(item.subcategory)}</div>
      <div class="k">建议落盘名</div><div class="v diff-new">${esc(item.cleaned_name)}</div>
      <div class="k">清洗原因</div><div class="v">${esc(item.reason || '无需清洗')}</div>
    </div>
    <div class="field-row">
      <div class="field"><label>书名</label><input id="d-title" value="${esc(m.title)}"></div>
      <div class="field"><label>作者</label><input id="d-author" value="${esc(m.author)}"></div>
    </div>
    <div class="field-row">
      <div class="field"><label>系列</label><input id="d-series" value="${esc(m.series)}"></div>
      <div class="field"><label>出版年</label><input id="d-year" value="${esc(m.year)}"></div>
    </div>
    <div class="field-row">
      <div class="field"><label>出版社</label><input id="d-pub" value="${esc(m.publisher)}"></div>
      <div class="field"><label>ISBN</label><input id="d-isbn" value="${esc(m.isbn)}"></div>
    </div>
    <div class="field"><label>主题（逗号分隔）</label><input id="d-subj" value="${esc((m.subjects || []).join(', '))}"></div>
    <div style="display:flex;gap:8px;justify-content:flex-end;flex-wrap:wrap;margin-top:12px">
      <button class="btn" id="d-lookup">在线书目核对</button>
      <button class="btn btn-primary" id="d-preview" ${item.writeback_supported ? '' : 'disabled'}>预览 EPUB 回写</button>
      <button class="btn" id="d-close">关闭</button>
    </div>
    <div class="hint" style="margin-top:10px">${item.writeback_supported ? '当前为带内嵌元数据的 EPUB，支持安全回写' : '此格式仅支持清洗预览与整理入库时的落盘名规范化，不改动源文件内嵌元数据'}</div>`);
  const collect = () => ({ ...m,
    title: $('#d-title').value.trim(), author: $('#d-author').value.trim(),
    series: $('#d-series').value.trim(), year: $('#d-year').value.trim(),
    publisher: $('#d-pub').value.trim(), isbn: $('#d-isbn').value.trim(),
    subjects: $('#d-subj').value.split(',').map(x => x.trim()).filter(Boolean),
  });
  $('#d-close').onclick = closeModal;
  $('#d-lookup').onclick = async () => {
    try {
      const found = await api('/api/metadata/lookup', 'POST', { meta: collect() });
      ['title', 'author', 'year', 'publisher', 'isbn'].forEach(k => { const el = $('#d-' + ({ year: 'year', title: 'title', author: 'author', publisher: 'pub', isbn: 'isbn' }[k])); if (el && found[k]) el.value = found[k]; });
      if (found.subjects?.length) $('#d-subj').value = found.subjects.join(', ');
      toast('已用在线书目补全空字段（未覆盖已有值）');
    } catch (e) { toast(e.message, true); }
  };
  $('#d-preview').onclick = () => writebackModal({ src: item.path, meta: collect() }, null, null, true);
}

/* ---------------- 操作台账 ---------------- */
async function loadLedger() {
  S.ledger = await api('/api/batches');
  const host = $('#ledger-panel');
  if (!S.ledger.length) {
    host.innerHTML = `<div class="empty"><div class="icon">≡</div><h3>还没有操作记录</h3><p>整理入库与去重的每次执行都会在这里留档，支持撤销、续跑与 CSV 导出。</p></div>`;
    return;
  }
  host.innerHTML = `<div class="ledger-list">${S.ledger.map(b => `<div class="ledger-row">
    <div class="ledger-main">
      <div class="ledger-title">${badge(b.status)} <span>${b.kind === 'organize' ? '整理入库' : '多格式去重'}</span> <span class="hint" style="margin:0">${b.summary.total} 项 · 完成 ${b.summary.done} / 待执行 ${b.summary.pending} / 失败 ${b.summary.failed} / 拦截 ${b.summary.blocked}</span></div>
      <div class="ledger-meta">${esc(b.id)} · ${new Date(b.created * 1000).toLocaleString('zh-CN')} · ${esc(b.root)}</div>
    </div>
    <div class="ledger-actions">
      <button class="btn btn-sm" data-led="detail" data-id="${esc(b.id)}" data-kind="${esc(b.kind)}">查看明细</button>
      ${b.canUndo ? `<button class="btn btn-danger btn-sm" data-led="undo" data-id="${esc(b.id)}" data-kind="${esc(b.kind)}">撤销</button>` : ''}
      ${['executed', 'interrupted', 'failed'].includes(b.status) && b.summary.pending > 0 ? `<button class="btn btn-sm" data-led="retry" data-id="${esc(b.id)}" data-kind="${esc(b.kind)}">续跑</button>` : ''}
      <a class="btn btn-ghost btn-sm" href="/api/export/${encodeURIComponent(b.id)}">CSV</a>
      ${!['planning', 'running'].includes(b.status) ? `<button class="btn btn-ghost btn-sm" data-led="delete" data-id="${esc(b.id)}">删除记录</button>` : ''}
    </div>
  </div>`).join('')}</div>`;
  $$('[data-led]', host).forEach(btn => btn.onclick = () => {
    const id = btn.dataset.id, kind = btn.dataset.kind, act = btn.dataset.led;
    if (act === 'detail') {
      api(`/api/batch/${encodeURIComponent(id)}`).then(b => {
        S.batches[kind] = b;
        S.page = 0; S.statusFilter = 'all'; S.selected.clear();
        openModal(b.kind === 'organize' ? '整理入库 · 批次明细' : '去重 · 批次明细', '<div id="ledger-detail-host"></div>');
        renderBatch(kind, '#ledger-detail-host', true);
      }).catch(e => toast(e.message, true));
    } else if (act === 'delete') {
      confirmRun('只删除台账记录，不触碰任何源文件。确认删除？', async () => {
        await api(`/api/batch/${encodeURIComponent(id)}`, 'DELETE');
        await loadLedger(); toast('记录已删除');
      });
    } else if (act === 'undo' || act === 'retry') {
      confirmRun(act === 'undo' ? '确认撤销本批次？将逆序恢复已移动的文件。' : '确认续跑待执行项？', async () => {
        await api(`/api/batch/${encodeURIComponent(id)}/apply`, 'POST', { action: act });
        await loadLedger(); toast(act === 'undo' ? '已提交撤销' : '已提交续跑');
      });
    }
  });
}

/* ---------------- 初始化 ---------------- */
$('#modal-close').onclick = closeModal;
$('#modal').onclick = e => { if (e.target.id === 'modal') closeModal(); };
window.addEventListener('keydown', e => { if (e.key === 'Escape') closeModal(); });
$$('.nav-item').forEach(b => b.onclick = () => switchView(b.dataset.view));
$('#btn-refresh').onclick = () => loadState().then(() => toast('状态已刷新')).catch(e => toast(e.message, true));
$('#btn-save-root').onclick = async () => {
  if (!currentRoot()) { toast('请输入目录路径', true); return; }
  try {
    const c = structuredClone(S.config); c.root = currentRoot();
    await api('/api/config', 'PUT', c);
    await loadState(); toast('根目录已应用');
  } catch (e) { toast(e.message, true); }
};
$('#btn-plan-organize').onclick = () => startPlan('organize');
$('#btn-plan-dedup').onclick = () => startPlan('dedup');
$('#btn-scan-meta').onclick = scanMetadata;
$('#btn-reload-ledger').onclick = () => loadLedger().catch(e => toast(e.message, true));
$('#btn-save-settings').onclick = () => saveSettings().then(() => toast('设置已保存')).catch(() => {});
$('#meta-only-dirty').onchange = renderMetadata;
$('#meta-filter').oninput = renderMetadata;
$('#dedup-threshold').oninput = e => { $('#dedup-threshold-val').textContent = `${e.target.value}%`; };

loadState().then(() => {
  renderBatch('organize');
  renderBatch('dedup');
  renderMetadata();
}).catch(e => toast(e.message, true));
