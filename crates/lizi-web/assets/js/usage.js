const usageFormatting = (() => {
  function formatUsd(cost) {
    return cost > 0 && cost < 0.000001 ? '< $0.000001' : `$${cost.toFixed(6)}`;
  }

  function formatUsage(usage) {
    const input = usage.input_tokens || 0;
    const read = usage.cache_read_tokens || 0;
    const write = usage.cache_write_tokens || 0;
    const totalInput = input + read + write;
    const output = usage.output_tokens || 0;
    if (totalInput === 0 && output === 0) return '未获取用量';

    // Older usage records included cached tokens in the OpenAI input count.
    const version = usage.price_table_version || '';
    const legacyInput = usage.raw_input_tokens == null ||
      (!version && totalInput > 0 && usage.raw_input_tokens === 0);
    const parts = [legacyInput ? '历史输入口径未分项' : `输入 ${totalInput.toLocaleString('zh-CN')}`];
    parts.push(`输出 ${output.toLocaleString('zh-CN')}`);
    if (!legacyInput && totalInput > 0) {
      const hit = Math.round((read / totalInput) * 1000) / 10;
      parts.push(`缓存命中 ${hit}%`);
    }

    const cost = usage.estimated_cost_usd;
    if (!Number.isFinite(cost) || cost < 0) {
      parts.push('费用未知');
      return parts.join(' · ');
    }
    const amount = formatUsd(cost);
    if (legacyInput || version === 'legacy') {
      parts.push(`历史费用估算 ${amount}`);
    } else if (version.includes('mock')) {
      parts.push(`模拟费用 ${amount}`);
    } else if (usage.estimated === true) {
      parts.push(`费用估算 ${amount}（模型价格或用量未确认）`);
    } else {
      parts.push(`费用 ${amount}`);
    }
    return parts.join(' · ');
  }

  return { formatUsage };
})();
