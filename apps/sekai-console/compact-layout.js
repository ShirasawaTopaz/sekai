export function mount(root, { workspace, navigation, inspector }) {
  if (![workspace, navigation, inspector].every(element => element?.parentElement === root)) {
    throw new Error('无法挂载紧凑工作区');
  }
  root.dataset.layout = 'compact';
  return () => { delete root.dataset.layout; };
}

export function layoutPicker(title, select) {
  const control = document.createElement('button');
  control.type = 'button';
  control.className = 'button secondary';
  control.textContent = title;
  control.onclick = () => {
    select.selectedIndex = (select.selectedIndex + 1) % select.options.length;
    select.dispatchEvent(new Event('change'));
  };
  return control;
}
