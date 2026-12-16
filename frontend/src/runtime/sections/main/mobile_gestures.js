/* ===== migrated source: main/mobile_gestures.js ===== */
/* Touch-only sidebar swipe gestures and drawer auto-collapse on conversation
 * select. Lives in `mobile-panels-runtime.generated.js` so desktop sessions
 * never download touch gesture wiring. */
(function initMobileGestures() {
  if (!("ontouchstart" in window)) return;

  let touchStartX = 0, touchStartY = 0, touchDelta = 0, tracking = false, direction = null;
  const EDGE_WIDTH = 30;
  const SWIPE_THRESHOLD = 60;

  function _isMobileOverlayOpen() {
    return !!document.querySelector(
      ".mobile-bottom-sheet.open, .mobile-panel-portaled.visible, " +
      ".mobile-panel-backdrop.open, .mobile-bottom-sheet-backdrop.open");
  }

  document.addEventListener("touchstart", function (e) {
    if (_isMobileOverlayOpen()) { tracking = false; return; }
    const t = e.touches[0];
    touchStartX = t.clientX;
    touchStartY = t.clientY;
    touchDelta = 0;
    direction = null;
    const sidebar = document.getElementById("sidebar");
    if (!sidebar) return;
    const isCollapsed = sidebar.classList.contains("collapsed");
    if (isCollapsed && touchStartX < EDGE_WIDTH) {
      tracking = true;
    } else if (!isCollapsed) {
      tracking = true;
    }
  }, { passive: true });

  document.addEventListener("touchmove", function (e) {
    if (!tracking) return;
    const t = e.touches[0];
    const dx = t.clientX - touchStartX;
    const dy = t.clientY - touchStartY;
    if (!direction) {
      if (Math.abs(dx) > 8 || Math.abs(dy) > 8) {
        direction = Math.abs(dx) > Math.abs(dy) ? "horizontal" : "vertical";
      }
    }
    if (direction === "horizontal") {
      touchDelta = dx;
    }
  }, { passive: true });

  document.addEventListener("touchend", function () {
    if (!tracking || direction !== "horizontal") {
      tracking = false;
      return;
    }
    const sidebar = document.getElementById("sidebar");
    if (sidebar) {
      const isCollapsed = sidebar.classList.contains("collapsed");
      if (isCollapsed && touchDelta > SWIPE_THRESHOLD) {
        toggleSidebar();
      } else if (!isCollapsed && touchDelta < -SWIPE_THRESHOLD) {
        toggleSidebar();
      }
    }
    tracking = false;
  }, { passive: true });

  document.addEventListener("click", function (e) {
    if (!isMobileViewport()) return;
    document.querySelectorAll(".toolbar-submenu.open").forEach(sub => {
      if (!sub.contains(/** @type {Node} */ (e.target))) sub.classList.remove("open");
    });
    const pw = document.querySelector(".preset-toggle-wrapper.open");
    if (pw && !pw.contains(/** @type {Node} */ (e.target))) pw.classList.remove("open");
  });
})();

(function patchMobileConvSelect() {
  document.addEventListener("click", function (e) {
    if (!isDrawerViewport()) return;
    if (!(e.target instanceof Element)) return;
    const convItem = e.target.closest(".conv-item");
    if (convItem) {
      setTimeout(() => {
        const sidebar = document.getElementById("sidebar");
        if (sidebar && !sidebar.classList.contains("collapsed")) {
          toggleSidebar();
        }
      }, 150);
    }
  });
})();
