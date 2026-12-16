async function start() {
  const { scope, panels } = await sekaiPlugin.context();
  document.querySelector('#scope').textContent = '工作区 #' + scope.workspace_id +
    (scope.session_id ? ' · 会话 #' + scope.session_id : '');
  const output = document.querySelector('#output');
  for (const panel of panels) {
    panel.actions.forEach((label, index) => {
      const action = document.createElement('button');
      action.textContent = label;
      action.onclick = async () => {
        try {
          const result = await sekaiPlugin.invokePanelAction(panel.id, index);
          output.textContent = result.ok ? result.result.display ?? JSON.stringify(result.result.data) : result.error.message;
        } catch (error) { output.textContent = error.message; }
      };
      document.querySelector('#actions').append(action);
    });
  }
}
start().catch(error => { document.querySelector('#output').textContent = error.message; });
