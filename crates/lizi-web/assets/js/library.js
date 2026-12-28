/* Project document library and reviewed skill evolution. */
globalThis.LiziLibrary = (() => {
  function el(tag, cls = '', text = '') {
    const node = document.createElement(tag);
    node.className = cls;
    node.textContent = text;
    return node;
  }
  function button(text, action, solid = false) {
    const node = el('button', solid ? 'btn-solid' : 'btn-outline', text);
    node.type = 'button';
    node.addEventListener('click', async () => {
      node.disabled = true;
      try { await action(); }
      finally { node.disabled = false; }
    });
    return node;
  }
  function input(placeholder, value = '') {
    const node = el('input', 'lib-input');
    node.placeholder = placeholder;
    node.value = value;
    return node;
  }
  function row(...children) {
    const node = el('div', 'lib-row');
    node.append(...children);
    return node;
  }
  function field(text, control) {
    const label = el('label', 'lib-field', text);
    label.append(control);
    return label;
  }
  async function request(path, payload) {
    const result = await fetch(path, payload === undefined ? {} : {
      method: 'POST',
      headers: { 'Content-Type':'application/json' },
      body: JSON.stringify(payload),
    });
    const data = await result.json();
    if (!result.ok) throw new Error(data.error || '操作失败');
    return data;
  }
  function date(value) { return value ? new Date(value).toLocaleString() : '未知时间'; }
  function docTitle(doc) { return doc.source + ' · ' + doc.chunk_count + ' 个片段'; }
  const outcomes = {
    verified: '验证通过', verification_failed: '验证失败',
    error: '任务出错', partial: '部分完成', unverified: '未验证',
  };

  async function copyText(text, notify) {
    try {
      await navigator.clipboard.writeText(text);
      notify('已复制到剪贴板。');
    } catch (_) {
      notify('无法自动复制，请选中引用或来源文字手动复制。', true);
    }
  }

  function hitCard(hit, notify) {
    const card = el('article', 'lib-card');
    card.append(el('strong', '', hit.source + ' · 提取文本第 ' + hit.start_line + '–' + hit.end_line + ' 行'));
    const citation = el('code', 'lib-cite', hit.citation);
    card.append(citation, el('pre', 'lib-excerpt', hit.text || ''), row(
      button('复制引用', () => copyText(hit.citation, notify)),
      button('复制带来源的片段', () => copyText(
        hit.source + ' · 提取文本第 ' + hit.start_line + '–' + hit.end_line + ' 行\n' + hit.citation + '\n' + (hit.text || ''), notify))));
    const details = el('details', 'lib-meta');
    details.append(el('summary', '', '引用详情'), el('div', '', '文档 SHA-256 ' + hit.source_sha256),
      el('div', '', '导入时间 ' + date(hit.imported_at)));
    card.append(details);
    return card;
  }

  async function mount(root, options = {}) {
    if (!root) return;
    const generation = String((Number(root.dataset.libraryMount || 0) + 1));
    root.dataset.libraryMount = generation;
    root.replaceChildren();
    const shell = el('section', 'library-panel');
    const notice = el('p', 'lib-notice', '正在读取当前项目…');
    notice.setAttribute('role', 'status');
    shell.append(notice);
    root.append(shell);
    const alive = () => root.dataset.libraryMount === generation && root.isConnected;
    const notify = (message, failed = false) => {
      if (!alive()) return;
      notice.textContent = message;
      notice.classList.toggle('lib-error', failed);
    };
    let projectId;
    const getData = () => request('/api/library?project_id=' + encodeURIComponent(projectId));
    const post = (path, payload = {}) => request(path, {...payload, project_id: projectId});
    try {
      const projects = await request('/api/projects');
      if (!alive()) return;
      projectId = projects.active_project_id;
      if (!projectId || !projects.has_project) {
        notify('打开项目后可导入文档、检索知识和审阅技能。');
        const pick = options.onPickProject || (typeof pickLocalProjectFolder === 'function' ? pickLocalProjectFolder : null);
        if (pick) shell.append(button('选择项目文件夹', async () => {
          try {
            await pick();
            if (alive()) await mount(root, {...options, projectId: undefined});
          } catch (error) { notify(error.message, true); }
        }, true));
        return;
      }
      if (options.projectId != null && options.projectId !== projectId) {
        notify('当前项目已变化，请重新打开知识库。', true);
        return;
      }
      const docs = el('div', 'lib-list');
      const skills = el('div', 'lib-list');
      const searchResults = el('div', 'lib-list');
      const importReport = el('div', 'lib-list');
      const path = input('例如 docs/合同说明.md 或 docs/');
      path.setAttribute('aria-label', '选择的资料路径，也可手动输入');
      const picker = el('div', 'lib-picker');
      picker.hidden = true;
      let browseGeneration = 0;
      const choose = selected => {
        path.value = selected;
        picker.hidden = true;
        notify('已选择 ' + selected + '，点击导入或刷新索引开始导入。');
      };
      async function browse(directory = '.') {
        const current = ++browseGeneration;
        picker.hidden = false;
        picker.replaceChildren(el('p', 'lib-meta', '正在读取项目文件夹…'));
        try {
          const data = await request('/api/library/browse?' + new URLSearchParams({project_id: projectId, path: directory}));
          if (!alive() || current !== browseGeneration || data.project_id !== projectId) return;
          const heading = el('strong', 'lib-path', data.path === '.' ? '项目根目录' : data.path);
          const controls = row(heading);
          if (data.parent !== null) {
            controls.append(button('返回上级', () => browse(data.parent)), button('选择当前文件夹', () => choose(data.path), true));
          }
          controls.append(button('关闭选择器', () => { picker.hidden = true; ++browseGeneration; }));
          const entries = el('div', 'lib-picker-list');
          for (const entry of data.entries) {
            const line = el('div', 'lib-picker-entry');
            const isDirectory = entry.kind === 'directory';
            const label = el('span', '', entry.name);
            label.title = entry.path;
            line.append(el('span', 'lib-meta', isDirectory ? '文件夹' : '文档'), label,
              isDirectory ? button('打开', () => browse(entry.path)) : button('选择', () => choose(entry.path)));
            if (isDirectory) line.append(button('选择', () => choose(entry.path)));
            entries.append(line);
          }
          if (!data.entries.length) entries.append(el('p', 'lib-meta', '这里暂无可导入文档或子文件夹。'));
          picker.replaceChildren(controls, entries);
          if (data.limit_reached) picker.append(el('p', 'lib-meta', '当前目录条目较多，仅展示部分资料。可以手动填写已知的项目内相对路径。'));
        } catch (error) {
          if (!alive() || current !== browseGeneration) return;
          picker.replaceChildren(el('p', 'lib-error', error.message), row(button('返回根目录', () => browse('.')), button('关闭选择器', () => { picker.hidden = true; })));
          notify(error.message, true);
        }
      }
      const modelAccess = el('input');
      modelAccess.type = 'checkbox';
      const permit = el('label', 'lib-checkbox');
      permit.append(modelAccess, document.createTextNode(' 允许对话模型检索命中的片段'));
      const importButton = button('导入或刷新索引', async () => {
        if (!path.value.trim()) { notify('请输入项目内的文档或文件夹路径。', true); return; }
        if (modelAccess.checked) {
          const ok = globalThis.LiziAsk
            ? await globalThis.LiziAsk('允许当前项目的对话模型使用这些片段？命中的文本可能发送给已配置的对话模型服务。', { title: '允许模型检索' })
            : confirm('允许当前项目的对话模型使用这些片段？命中的文本可能发送给已配置的对话模型服务。');
          if (!ok) return;
        }
        notify('正在提取文档并更新索引…');
        importReport.replaceChildren();
        try {
          const report = await post('/api/library/import', {path: path.value.trim(), model_access: modelAccess.checked});
          if (!alive()) return;
          const changed = report.imported.filter(item => item.changed).length;
          notify('已更新 ' + changed + ' 项，未变化 ' + (report.imported.length - changed) + ' 项，跳过 ' + report.skipped_entries + ' 项，失败 ' + report.failures.length + ' 项。');
          if (report.limit_reached) importReport.append(el('p', 'lib-meta', '达到本次文件扫描上限。可分次导入子文件夹。'));
          if (report.imported.length) {
            const imported = el('details', 'lib-meta');
            imported.append(el('summary', '', '查看本次导入文档（' + report.imported.length + '）'));
            for (const item of report.imported) imported.append(el('p', '', item.document.source + ' · ' + (item.changed ? '已更新' : '未变化')));
            importReport.append(imported);
          }
          for (const item of report.imported) {
            if (item.embedding_warning) importReport.append(el('p', 'lib-meta', item.document.source + ' · ' + item.embedding_warning));
          }
          for (const failure of report.failures) importReport.append(el('p', 'lib-error', failure.source + ' · ' + failure.reason));
          await reload();
        } catch (error) { notify(error.message, true); }
      }, true);
      const importSection = el('section', 'lib-section');
      importSection.append(el('h3','', '导入项目资料'),
        row(button('选择项目资料', () => browse('.'), true), el('span', 'lib-meta', '选择文档或整个子文件夹')),
        picker, el('p', 'lib-meta', '选中的资料或手动填写项目内相对路径'), row(path, importButton), permit,
        el('p', 'lib-meta', '支持常见文本、Word、Excel、PPT 和 PDF。导入时检测隐藏文件、链接与疑似含有凭据的文档。默认仅供本地检索，再次导入会按当前勾选状态更新模型授权。'),
        importReport);

      const query = input('输入关键词或问题');
      const citationQuery = input('粘贴 [KB:…] 引用标识');
      const runSearch = button('检索', async () => {
        if (!query.value.trim()) { notify('请输入查询内容。', true); return; }
        try {
          const result = await post('/api/library/search', {query: query.value.trim(), limit: 12});
          if (!alive()) return;
          searchResults.replaceChildren();
          searchResults.append(el('p','lib-meta', result.hits.length ? '找到 ' + result.hits.length + ' 个片段' : '暂无匹配片段，试试其他关键词。'));
          const method = el('details', 'lib-meta');
          method.append(el('summary', '', '检索详情'), el('p', '', (result.dense_used ? '语义向量、稀疏向量和关键词' : '稀疏向量和关键词') + (result.embedding_warning ? ' · ' + result.embedding_warning : '')));
          searchResults.append(method);
          for (const hit of result.hits) searchResults.append(hitCard(hit, notify));
          notify('检索完成，找到 ' + result.hits.length + ' 个片段。');
        } catch (error) { notify(error.message, true); }
      }, true);
      query.addEventListener('keydown', event => { if (event.key === 'Enter') runSearch.click(); });
      const lookup = button('定位引用', async () => {
        const found = /^\[KB:([^:\]]+):([^:\]]+)\]$/.exec(citationQuery.value.trim());
        if (!found) { notify('请输入完整的 [KB:文档:片段] 标识。', true); return; }
        try {
          const params = new URLSearchParams({project_id: projectId, document_id: found[1], chunk_id: found[2]});
          const hit = await request('/api/library/citation?' + params);
          if (!alive()) return;
          searchResults.replaceChildren(hitCard(hit, notify));
          notify('已定位引用。');
        } catch (error) { notify(error.message, true); }
      });
      const searchSection = el('section','lib-section');
      searchSection.append(el('h3','', '检索与定位引用'), row(query, runSearch), row(citationQuery, lookup), searchResults);

      const embedding = el('details','lib-section');
      embedding.append(el('summary','', '高级设置 · 本地语义向量服务'));
      const endpoint = input('http://127.0.0.1:11434/v1/embeddings');
      const model = input('本地 embedding 模型名称');
      embedding.append(el('p','lib-meta','默认在本机完成关键词和稀疏向量检索。可显式配置回环地址的 OpenAI 兼容向量接口。启用后需重新导入文档生成语义向量。'),
        field('回环地址', endpoint), field('模型', model),
        row(button('启用本地语义向量', async () => {
          try {
            const ok = globalThis.LiziAsk
              ? await globalThis.LiziAsk('启用后，导入文档和搜索查询会发送到此本机向量服务。是否继续？', { title: '启用本地语义向量' })
              : confirm('启用后，导入文档和搜索查询会发送到此本机向量服务。是否继续？');
            if (!ok) return;
            await post('/api/library/embedding', {config: {endpoint: endpoint.value.trim(), model: model.value.trim()}});
            notify('已保存本地向量服务配置。重新导入文档即可生成向量。');
            await reload();
          } catch(error) { notify(error.message, true); }
        }), button('停用', async () => {
          try {
            await post('/api/library/embedding', {config: null});
            notify('已停用语义向量服务。');
            await reload();
          } catch(error) { notify(error.message, true); }
        }))
      );

      const docSection = el('section','lib-section');
      docSection.append(el('h3','', '已导入文档'), docs);
      function renderDocuments(entries) {
        docs.replaceChildren();
        if (!entries.length) docs.append(el('p','lib-meta','当前项目暂无文档索引。'));
        for (const doc of entries) {
          const item = el('article','lib-card');
          item.append(el('strong','',docTitle(doc)), el('p','lib-meta',
            date(doc.imported_at) + ' · ' + (doc.model_access ? '已授权模型检索' : '仅本地面板检索')));
          const details = el('details', 'lib-meta');
          details.append(el('summary', '', '索引详情'), el('p', '', 'SHA-256 ' + doc.source_sha256),
            el('p', '', doc.dense_indexed ? '含语义向量' : '关键词与稀疏向量'));
          item.append(details);
          item.append(row(button('复制来源路径', () => copyText(doc.source, notify)), button(doc.model_access ? '撤销模型授权' : '授权模型检索', async () => {
            try {
              if (!doc.model_access) {
                const ok = globalThis.LiziAsk
                  ? await globalThis.LiziAsk('允许对话模型检索此文档？命中片段可能发送给已配置的对话模型服务。', { title: '允许模型检索' })
                  : confirm('允许对话模型检索此文档？命中片段可能发送给已配置的对话模型服务。');
                if (!ok) return;
              }
              await post('/api/library/documents/' + encodeURIComponent(doc.id) + '/access',
                {expected_sha256: doc.source_sha256, model_access: !doc.model_access});
              notify('文档模型检索权限已更新。');
              searchResults.replaceChildren();
              await reload();
            } catch(error) { notify(error.message, true); }
          }), button('移除索引', async () => {
            const ok = globalThis.LiziAsk
              ? await globalThis.LiziAsk('从知识库删除此文档的索引和片段？原始文件将保留。', { title: '移除文档索引', confirmText: '移除', danger: true })
              : confirm('从知识库删除此文档的索引和片段？原始文件将保留。');
            if (!ok) return;
            try {
              await post('/api/library/documents/' + encodeURIComponent(doc.id) + '/remove',
                {expected_sha256: doc.source_sha256});
              notify('已移除文档索引。');
              searchResults.replaceChildren();
              await reload();
            } catch(error) { notify(error.message, true); }
          })));
          docs.append(item);
        }
      }

      const skillSection = el('section','lib-section');
      skillSection.append(el('h3','', '经验与技能进化'),
        el('p','lib-meta','从已验证任务及有记录的失败提炼候选技能。审阅确认后参与相关对话的上下文召回；后续任务结果作为版本评估记录。'),skills);

      function renderSkills(entries) {
        skills.replaceChildren();
        if (!entries.length) skills.append(el('p','lib-meta','暂无技能提炼记录。完成有实际检查或操作证据的任务后将在这里出现候选。'));
        for (const skill of entries.slice().reverse()) {
          const item = el('article','lib-card');
          const active = skill.revisions.find(rev => rev.id === skill.active_revision);
          const reviews = skill.assessments || [];
          item.append(el('strong','',skill.title),el('p','lib-meta', active ? '已启用 · ' + date(active.reviewed_at) : '未启用'));
          if (reviews.length) {
            const evaluation = el('details');
            const passed = reviews.filter(record => record.outcome === 'verified').length;
            evaluation.append(el('summary','','已召回的任务记录 ' + reviews.length + ' 次 · 验证通过 ' + passed + ' 次'),
              el('p','lib-meta','记录反映召回后任务的实际终态，不能据此单独判断技能导致的效果。'));
            for (const evidence of reviews.slice().reverse()) {
              evaluation.append(el('p','lib-meta',
                date(evidence.assessed_at) + ' · ' + (outcomes[evidence.outcome] || evidence.outcome) +
                ' · 检查 ' + evidence.check_attempts + ' 次 / 失败 ' + evidence.check_failures +
                ' 次 · 工具失败 ' + evidence.tool_failures + ' 次\n' +
                '来源 ' + evidence.source_session_id + ' / ' + evidence.source_event_id +
                ' · 版本 ' + evidence.revision_id));
            }
            item.append(evaluation);
          }
          const revisions = el('details');
          revisions.open = skill.revisions.some(rev => rev.decision === 'pending');
          revisions.append(el('summary','','技能版本 ' + skill.revisions.length + ' 个'));
          for (const rev of skill.revisions.slice().reverse()) {
            const version = el('div','lib-version');
            const status = rev.id === skill.active_revision ? '当前启用' :
              rev.decision === 'pending' ? '待审核' : rev.decision === 'accepted' ? '历史已确认' : '已拒绝';
            version.append(el('strong','',status + ' · ' + (outcomes[rev.outcome] || rev.outcome)),el('p','lib-meta',
              date(rev.created_at) + ' · ' + rev.source_session_id + ' / ' + rev.source_event_id));
            if (rev.decision === 'pending') {
              const text = el('textarea','lib-input');
              text.value = rev.content;
              text.rows = 7;
              text.maxLength = 6000;
              version.append(text,row(button('确认并启用', async () => {
                const ok = globalThis.LiziAsk
                  ? await globalThis.LiziAsk('确认该技能用于今后相关任务的模型上下文？', { title: '启用技能' })
                  : confirm('确认该技能用于今后相关任务的模型上下文？');
                if (!ok) return;
                try {
                  await post('/api/library/skills/' + encodeURIComponent(skill.id) + '/review',
                    {revision_id: rev.id, accept: true, content: text.value, expected_active_revision: skill.active_revision});
                  notify('已确认新版本。');
                  await reload();
                } catch(error) { notify(error.message, true); }
              },true),button('拒绝草稿', async () => {
                try {
                  await post('/api/library/skills/' + encodeURIComponent(skill.id) + '/review',
                    {revision_id: rev.id, accept: false, expected_active_revision: skill.active_revision});
                  notify('已拒绝建议。');
                  await reload();
                } catch(error) { notify(error.message, true); }
              })));
            } else {
              version.append(el('pre','lib-excerpt',rev.content));
              if (rev.decision === 'accepted' && rev.id !== skill.active_revision) {
                version.append(button('恢复此版本', async () => {
                  try {
                    await post('/api/library/skills/' + encodeURIComponent(skill.id) + '/rollback',
                      {expected_active_revision: skill.active_revision, restore_revision: rev.id});
                    notify('已恢复历史版本。');
                    await reload();
                  } catch(error) { notify(error.message, true); }
                }));
              }
            }
            revisions.append(version);
          }
          item.append(revisions);
          if (active) item.append(button('停用技能', async () => {
            try {
              await post('/api/library/skills/' + encodeURIComponent(skill.id) + '/rollback',
                {expected_active_revision: skill.active_revision, restore_revision: null});
              notify('已停用技能。');
              await reload();
            } catch(error) { notify(error.message, true); }
          }));
          skills.append(item);
        }
      }

      async function reload() {
        const data = await getData();
        if (!alive() || data.project_id !== projectId) return;
        renderDocuments(data.documents || []);
        renderSkills(data.skills || []);
        endpoint.value = data.embedding?.endpoint || '';
        model.value = data.embedding?.model || '';
      }
      const documentPane = el('div','lib-pane');
      documentPane.append(importSection,searchSection,docSection,embedding);
      const switchSection = section => {
        const showSkills = section === 'skills';
        documentPane.hidden = showSkills;
        skillSection.hidden = !showSkills;
        documentTab.classList.toggle('lib-selected', !showSkills);
        skillTab.classList.toggle('lib-selected', showSkills);
        documentTab.setAttribute('aria-pressed', String(!showSkills));
        skillTab.setAttribute('aria-pressed', String(showSkills));
      };
      const documentTab = button('文档知识库', () => switchSection('documents'));
      const skillTab = button('经验与技能', () => switchSection('skills'));
      shell.prepend(row(documentTab, skillTab));
      shell.append(documentPane, skillSection);
      switchSection(options.section);
      await reload();
      notify('当前项目知识库');
    } catch(error) { notify(error.message, true); }
  }
  return { mount };
})();
