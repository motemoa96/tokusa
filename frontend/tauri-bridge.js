'use strict';

(function () {
  const tauri = window.__TAURI__;
  if (!tauri || !tauri.core) return;

  const invoke = (cmd, args) => tauri.core.invoke(cmd, args);
  const fireAndForget = (cmd, args) => {
    invoke(cmd, args).catch(() => {});
  };

  // Settled once events are received. A state asked for earlier could miss a change in between.
  let listening = Promise.resolve();

  window.usageApi = {
    getState: () => listening.then(() => invoke('get_state')),
    refresh: () => invoke('refresh_usage'),
    updateSettings: (patch) => invoke('update_settings', { patch }),
    // `pick` opens the file dialog at once instead of searching. No path is ever returned.
    connectService: (service, pick) => invoke('connect_service', { service, pick: Boolean(pick) }),
    relocateCli: (kind, pick) => invoke('relocate_cli', { kind, pick: Boolean(pick) }),
    checkRunEntry: () => invoke('check_run_entry'),
    togglePopup: () => fireAndForget('toggle_popup'),
    hidePopup: () => fireAndForget('hide_popup'),
    setPopupPinned: (pinned) => fireAndForget('set_popup_pinned', { pinned: Boolean(pinned) }),
    resizePopup: (height) => fireAndForget('resize_popup', { height: Number(height) || 560 }),
    resizeBar: (width, height) =>
      fireAndForget('resize_bar', { width: Number(width) || 460, height: Number(height) || 48 }),
    startBarDrag: () => fireAndForget('start_bar_drag'),
    updateBarDrag: () => fireAndForget('update_bar_drag'),
    endBarDrag: () => fireAndForget('end_bar_drag'),
    moveBarBy: (dx, dy) => fireAndForget('move_bar_by', { dx: Number(dx) || 0, dy: Number(dy) || 0 }),
    alignBar: (align) => invoke('align_bar', { align }),
    resetBarPosition: () => invoke('reset_bar_position'),
    openBarContextMenu: () => fireAndForget('open_bar_context_menu'),
    quitApp: () => fireAndForget('quit_app'),
    onStateUpdate: (callback) => {
      let unlistenFn = null;
      let disposed = false;
      listening = tauri.event
        .listen('state:update', (event) => {
          callback(event.payload);
        })
        .then((unlisten) => {
          if (disposed) {
            unlisten();
          } else {
            unlistenFn = unlisten;
          }
        })
        .catch(() => {});
      return () => {
        disposed = true;
        if (unlistenFn) unlistenFn();
      };
    },
  };
})();
