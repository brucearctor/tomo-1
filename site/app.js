(() => {
  const statusEl = document.getElementById('live-status');

  const announce = (message) => {
    if (!statusEl) return;
    statusEl.textContent = '';
    requestAnimationFrame(() => {
      statusEl.textContent = message;
    });
  };

  // Accessible WAI-ARIA tabs for Quickstart install methods
  const tablists = document.querySelectorAll('[role="tablist"]');
  for (const tablist of tablists) {
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));
    const activateTab = (nextTab, moveFocus = false) => {
      for (const tab of tabs) {
        const selected = tab === nextTab;
        tab.setAttribute('aria-selected', selected ? 'true' : 'false');
        tab.setAttribute('tabindex', selected ? '0' : '-1');
        const panelId = tab.getAttribute('aria-controls');
        if (panelId) {
          const panel = document.getElementById(panelId);
          if (panel) panel.hidden = !selected;
        }
      }
      if (moveFocus) nextTab.focus();
    };

    tabs.forEach((tab, idx) => {
      tab.addEventListener('click', () => activateTab(tab));
      tab.addEventListener('keydown', (event) => {
        let targetIdx = -1;
        if (event.key === 'ArrowRight') targetIdx = (idx + 1) % tabs.length;
        else if (event.key === 'ArrowLeft') targetIdx = (idx - 1 + tabs.length) % tabs.length;
        else if (event.key === 'Home') targetIdx = 0;
        else if (event.key === 'End') targetIdx = tabs.length - 1;
        if (targetIdx !== -1) {
          event.preventDefault();
          activateTab(tabs[targetIdx], true);
        }
      });
    });
  }

  // Copy-to-clipboard buttons for code snippets
  const copyButtons = document.querySelectorAll('.copy-btn');
  for (const button of copyButtons) {
    button.addEventListener('click', async () => {
      const wrap = button.closest('.code-wrap');
      const code = wrap?.querySelector('code');
      if (!code) return;
      const text = code.textContent ?? '';
      const original = button.textContent ?? 'Copy';
      try {
        await navigator.clipboard.writeText(text);
        button.textContent = 'Copied';
        announce('Copied command to clipboard.');
        window.setTimeout(() => {
          button.textContent = original;
        }, 1800);
      } catch {
        announce('Unable to copy automatically. Select and copy the command manually.');
      }
    });
  }
})();
