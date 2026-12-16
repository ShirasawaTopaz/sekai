// Fixed-height rows keep scroll offsets stable while the visible window changes.
export function virtualList(container, { rowHeight, limit, render, key = (_, index) => String(index) }) {
  const spacer = document.createElement('div');
  const items = document.createElement('div');
  container.classList.add('virtual-scroll');
  container.style.maxHeight = rowHeight * limit + 'px';
  items.className = 'virtual-items';
  container.replaceChildren(spacer, items);
  let rows = [];
  let first = -1;
  let last = -1;
  let frame;
  function paint(force = false) {
    const begin = Math.max(0, Math.floor(container.scrollTop / rowHeight) - 5);
    const end = Math.min(rows.length, begin + limit + 10);
    if (!force && begin === first && end === last) return;
    const focused = document.activeElement?.closest('[data-virtual-key]');
    const focusedKey = items.contains(focused) ? focused.dataset.virtualKey : null;
    first = begin;
    last = end;
    const children = [];
    for (let index = begin; index < end; index++) {
      const element = render(rows[index], index);
      element.dataset.virtualKey = key(rows[index], index);
      element.style.height = rowHeight + 'px';
      children.push(element);
    }
    items.style.top = begin * rowHeight + 'px';
    items.replaceChildren(...children);
    if (focusedKey !== null) {
      const element = children.find(item => item.dataset.virtualKey === focusedKey);
      if (element) element.focus({ preventScroll: true });
      else container.focus({ preventScroll: true });
    }
  }
  container.tabIndex = 0;
  container.addEventListener('scroll', () => {
    if (frame) return;
    frame = requestAnimationFrame(() => { frame = undefined; paint(); });
  }, { passive: true });
  container.addEventListener('keydown', event => {
    if (event.target === container && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
      event.preventDefault();
      container.scrollTop += (event.key === 'ArrowDown' ? 1 : -1) * rowHeight;
      paint();
      items.children[Math.min(5, items.children.length - 1)]?.focus({ preventScroll: true });
    }
  });
  return (next, reset = false) => {
    rows = next;
    spacer.style.height = rows.length * rowHeight + 'px';
    if (reset) container.scrollTop = 0;
    paint(true);
  };
}
