// Recover a view of an existing run using read-only snapshots. The stream's
// owner remains the server, and losing a connection never repeats its POST.
globalThis.LiziReconnect = (() => {
  function eventsUrl(sid, projectId) {
    return `/api/sessions/${encodeURIComponent(sid)}/events?project_id=${encodeURIComponent(projectId || '')}`;
  }

  async function read(sid, projectId, signal) {
    const res = await fetch(eventsUrl(sid, projectId), { cache: 'no-store', signal });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw Object.assign(new Error(data.error || '无法读取任务状态。'), { status: res.status });
    if (data.session_id !== sid || !Array.isArray(data.events) || typeof data.running !== 'boolean') {
      throw new Error('服务返回的任务状态不完整，请等待重新连接。');
    }
    return data;
  }

  function watch({ sid, projectId, current, onSnapshot, onUnavailable }) {
    let stopped = false;
    let timer = null;
    let controller = null;
    let failures = 0;

    const schedule = (ms) => {
      if (stopped) return;
      clearTimeout(timer);
      timer = setTimeout(poll, ms);
    };

    const stop = () => {
      stopped = true;
      clearTimeout(timer);
      controller?.abort();
      window.removeEventListener('online', wake);
      document.removeEventListener('visibilitychange', wake);
    };

    function wake() {
      if (!controller) schedule(0);
    }

    async function poll() {
      if (!current()) { stop(); return; }
      controller = new AbortController();
      const timeout = setTimeout(() => controller?.abort(), 10000);
      try {
        const data = await read(sid, projectId, controller.signal);
        if (stopped || !current()) { stop(); return; }
        failures = 0;
        if (!onSnapshot(data)) { stop(); return; }
        schedule(document.visibilityState === 'hidden' ? 1500 : 650);
      } catch (error) {
        if (stopped || !current()) { stop(); return; }
        onUnavailable(error);
        failures++;
        schedule(Math.min(8000, 650 * 2 ** Math.min(failures, 4)));
      } finally {
        clearTimeout(timeout);
        controller = null;
      }
    }

    window.addEventListener('online', wake);
    document.addEventListener('visibilitychange', wake);
    schedule(0);
    return { stop, wake };
  }

  // Tab-local storage survives a refresh but cannot transfer an automatic
  // recovery grant to other windows via localStorage.
  const recentKey = 'lizi-reconnect-recent-session';
  const tokenKey = (projectId, sid) => `lizi-reconnect-token:${JSON.stringify([projectId, sid])}`;
  function selected() {
    try { return JSON.parse(sessionStorage.getItem(recentKey)); } catch { return null; }
  }
  function markSelection(sid, projectId, reconnect) {
    try {
      if (sid && reconnect) sessionStorage.setItem(recentKey, JSON.stringify({ sid, projectId }));
      else sessionStorage.removeItem(recentKey);
    } catch { /* Tab storage is optional. */ }
  }
  function clearSelection(sid, projectId) {
    const item = selected();
    if (item?.sid === sid && item.projectId === projectId) markSelection(null, projectId, false);
  }
  function saveToken(projectId, sid, token) {
    try {
      if (typeof token === 'string' && token) sessionStorage.setItem(tokenKey(projectId, sid), token);
    } catch { /* A disabled store only removes automatic recovery. */ }
  }
  function getToken(projectId, sid) {
    try { return sessionStorage.getItem(tokenKey(projectId, sid)); } catch { return null; }
  }
  function clearToken(projectId, sid) {
    try { sessionStorage.removeItem(tokenKey(projectId, sid)); } catch { /* Optional storage. */ }
  }

  return { eventsUrl, read, watch, selected, markSelection, clearSelection, saveToken, getToken, clearToken };
})();
