const rendering = (() => {
  function escapeHtml(s) {
    return String(s || '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  // ==================== FULL MARKDOWN RENDERER (Tables + Code Copy + Lists) ====================
  function renderMarkdown(raw) {
    const text = String(raw || '');
    const blocks = [];
    const stripped = text.replace(/```([\w-]*)\n([\s\S]*?)```/g, (_, lang, code) => {
      const idx = blocks.length;
      const safeLang = escapeHtml(lang || 'text');
      const safeCode = escapeHtml(code.replace(/\n$/, ''));
      blocks.push(
        `<div class="code-block"><div class="code-head"><span>${safeLang}</span><button class="copy-btn">复制</button></div><pre><code>${safeCode}</code></pre></div>`
      );
      return `\u0000CODE_${idx}\u0000`;
    });

    const inline = (s) => {
      let o = escapeHtml(s);
      o = o.replace(/`([^`]+)`/g, '<code class="inline">$1</code>');
      o = o.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
      o = o.replace(/\*([^*]+)\*/g, '<em>$1</em>');
      return o;
    };

    const lines = stripped.split('\n');
    let html = '';
    let inUl = false;
    let inOl = false;

    const closeLists = () => {
      if (inUl) { html += '</ul>'; inUl = false; }
      if (inOl) { html += '</ol>'; inOl = false; }
    };

    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const trimmed = line.trim();

      if (trimmed.startsWith('\u0000CODE_') && trimmed.endsWith('\u0000')) {
        closeLists();
        html += blocks[Number(trimmed.slice(6, -1))] || '';
        continue;
      }

      if (
        trimmed.includes('|') &&
        i + 1 < lines.length &&
        /^\|?[\s:-]+\|[\s|:-]+$/.test(lines[i + 1].trim())
      ) {
        closeLists();
        const parseRow = (r) =>
          r.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
        const headers = parseRow(line);
        i++;
        let tbl = '<div class="md-table-wrap"><table><thead><tr>' + headers.map((h) => `<th>${inline(h)}</th>`).join('') + '</tr></thead><tbody>';
        while (i + 1 < lines.length && lines[i + 1].trim().includes('|') && lines[i + 1].trim() !== '') {
          i++;
          const cols = parseRow(lines[i]);
          tbl += '<tr>' + cols.map((c) => `<td>${inline(c)}</td>`).join('') + '</tr>';
        }
        tbl += '</tbody></table></div>';
        html += tbl;
        continue;
      }

      if (/^---+$/.test(trimmed)) {
        closeLists();
        html += '<hr />';
      } else if (trimmed.startsWith('### ')) {
        closeLists();
        html += `<h3>${inline(trimmed.slice(4))}</h3>`;
      } else if (trimmed.startsWith('## ')) {
        closeLists();
        html += `<h2>${inline(trimmed.slice(3))}</h2>`;
      } else if (trimmed.startsWith('# ')) {
        closeLists();
        html += `<h1>${inline(trimmed.slice(2))}</h1>`;
      } else if (trimmed.startsWith('> ')) {
        closeLists();
        html += `<blockquote>${inline(trimmed.slice(2))}</blockquote>`;
      } else if (/^[-*]\s+/.test(trimmed)) {
        if (inOl) { html += '</ol>'; inOl = false; }
        if (!inUl) { html += '<ul>'; inUl = true; }
        html += `<li>${inline(trimmed.replace(/^[-*]\s+/, ''))}</li>`;
      } else if (/^\d+\.\s+/.test(trimmed)) {
        if (inUl) { html += '</ul>'; inUl = false; }
        if (!inOl) { html += '<ol>'; inOl = true; }
        html += `<li>${inline(trimmed.replace(/^\d+\.\s+/, ''))}</li>`;
      } else if (trimmed === '') {
        closeLists();
      } else {
        closeLists();
        html += `<p>${inline(line)}</p>`;
      }
    }
    closeLists();
    return html;
  }

  function wireCopyButtons(el) {
    el.querySelectorAll('.copy-btn').forEach((btn) => {
      if (btn.dataset.wired) return;
      btn.dataset.wired = '1';
      btn.addEventListener('click', () => {
        const pre = btn.closest('.code-block')?.querySelector('pre');
        if (!pre) return;
        navigator.clipboard?.writeText(pre.textContent || '');
        btn.textContent = '已复制';
        setTimeout(() => (btn.textContent = '复制'), 1200);
      });
    });
  }

  function formatDiffHtml(text) {
    return escapeHtml(text)
      .split('\n')
      .map((line) => {
        if (line.startsWith('diff --git ') || line.startsWith('+++ ') || line.startsWith('--- ')) {
          return `<span class="diff-file-hdr">${line}</span>`;
        }
        if (line.startsWith('+')) return `<span class="diff-add">${line}</span>`;
        if (line.startsWith('-')) return `<span class="diff-del">${line}</span>`;
        if (line.startsWith('@@')) return `<span class="diff-hunk">${line}</span>`;
        return line;
      })
      .join('\n');
  }

  return { escapeHtml, renderMarkdown, wireCopyButtons, formatDiffHtml };
})();
