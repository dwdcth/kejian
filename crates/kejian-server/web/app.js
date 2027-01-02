/* 刻简离线 WebUI 原生交互脚本（零外部依赖、零危险 innerHTML） */
(function () {
  "use strict";

  var THEME_KEY = "kejian.theme";
  var ASIDE_KEY = "kejian.asideCollapsed";

  function applyTheme(theme) {
    var root = document.documentElement;
    if (theme === "light" || theme === "dark") {
      root.setAttribute("data-theme", theme);
    } else {
      root.removeAttribute("data-theme");
    }
  }

  function initTheme() {
    var saved = null;
    try {
      saved = window.localStorage.getItem(THEME_KEY);
    } catch (_err) {
      saved = null;
    }
    if (saved === "light" || saved === "dark") {
      applyTheme(saved);
    }
  }

  function toggleTheme() {
    var root = document.documentElement;
    var cur = root.getAttribute("data-theme");
    var next;
    if (cur === "dark") {
      next = "light";
    } else if (cur === "light") {
      next = "dark";
    } else {
      var prefersDark =
        window.matchMedia &&
        window.matchMedia("(prefers-color-scheme: dark)").matches;
      next = prefersDark ? "light" : "dark";
    }
    applyTheme(next);
    try {
      window.localStorage.setItem(THEME_KEY, next);
    } catch (_err) {
      /* ignore storage errors */
    }
    showToast(next === "dark" ? "已切换到深色主题" : "已切换到浅色主题");
  }

  function initAside() {
    var grid = document.getElementById("shell-grid");
    if (!grid) return;
    try {
      if (window.localStorage.getItem(ASIDE_KEY) === "1") {
        grid.classList.add("aside-collapsed");
      }
    } catch (_err) {
      /* ignore */
    }
  }

  function toggleAside() {
    var grid = document.getElementById("shell-grid");
    if (!grid) return;
    var collapsed = grid.classList.toggle("aside-collapsed");
    try {
      window.localStorage.setItem(ASIDE_KEY, collapsed ? "1" : "0");
    } catch (_err) {
      /* ignore */
    }
  }

  function showToast(msg) {
    var bar = document.getElementById("toast-bar");
    if (!bar) {
      bar = document.createElement("div");
      bar.id = "toast-bar";
      bar.className = "toast-bar";
      document.body.appendChild(bar);
    }
    var item = document.createElement("div");
    item.className = "toast";
    item.textContent = String(msg);
    bar.appendChild(item);
    window.setTimeout(function () {
      if (item.parentNode) item.parentNode.removeChild(item);
    }, 2800);
  }

  /* 非 HTTPS 局域网降级复制（textarea + document.execCommand('copy')） */
  function copyText(text) {
    var value = String(text || "");
    if (navigator.clipboard && window.isSecureContext) {
      navigator.clipboard.writeText(value).then(
        function () {
          showToast("已复制到剪贴板");
        },
        function () {
          fallbackCopy(value);
        }
      );
      return;
    }
    fallbackCopy(value);
  }

  function fallbackCopy(value) {
    var ta = document.createElement("textarea");
    ta.value = value;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.left = "-9999px";
    ta.style.top = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      showToast("已复制到剪贴板");
    } catch (_err) {
      showToast("复制失败，请手动选择复制");
    }
    document.body.removeChild(ta);
  }

  /* 时间轴拖拽移动与底部缩放（15 分钟栅格吸附） */
  var PX_PER_HOUR = 48;
  var MIN_STEP = 15;

  function pad2(n) {
    return n < 10 ? "0" + n : String(n);
  }

  function minutesToIso(dayStr, totalMin) {
    var clamped = Math.max(0, Math.min(24 * 60 - 1, Math.round(totalMin)));
    var h = Math.floor(clamped / 60);
    var m = clamped % 60;
    return dayStr + "T" + pad2(h) + ":" + pad2(m) + ":00Z";
  }

  function initTimelineDrag() {
    var canvas = document.getElementById("timeline-canvas");
    if (!canvas) return;
    var nowLine = canvas.querySelector(".tl-now-line");
    if (nowLine && !window.location.hash && nowLine.scrollIntoView) {
      nowLine.scrollIntoView({ block: "center", behavior: "instant" });
    }
    var dayStr = canvas.getAttribute("data-day") || "";
    var dragState = null;

    canvas.addEventListener("pointerdown", function (ev) {
      var target = ev.target;
      var handle = target.closest ? target.closest(".tl-resize-handle") : null;
      var block = target.closest ? target.closest(".tl-block") : null;
      if (!block) return;
      if (block.getAttribute("data-draggable") !== "true") return;
      ev.preventDefault();
      var startMin = parseInt(block.getAttribute("data-start-min") || "0", 10);
      var durMin = parseInt(block.getAttribute("data-dur-min") || "30", 10);
      dragState = {
        block: block,
        mode: handle ? "resize" : "move",
        originY: ev.clientY,
        startMin: startMin,
        durMin: durMin,
        curStart: startMin,
        curDur: durMin,
      };
      if (block.setPointerCapture) {
        try {
          block.setPointerCapture(ev.pointerId);
        } catch (_err) {
          /* ignore */
        }
      }
    });

    canvas.addEventListener("pointermove", function (ev) {
      if (!dragState) return;
      var deltaPx = ev.clientY - dragState.originY;
      var deltaMin =
        Math.round((deltaPx / PX_PER_HOUR) * 60 / MIN_STEP) * MIN_STEP;
      if (dragState.mode === "move") {
        var nextStart = Math.max(
          0,
          Math.min(24 * 60 - dragState.durMin, dragState.startMin + deltaMin)
        );
        dragState.curStart = nextStart;
        dragState.block.style.top = (nextStart / 60) * PX_PER_HOUR + "px";
      } else {
        var nextDur = Math.max(
          MIN_STEP,
          Math.min(24 * 60 - dragState.startMin, dragState.durMin + deltaMin)
        );
        dragState.curDur = nextDur;
        dragState.block.style.height = (nextDur / 60) * PX_PER_HOUR + "px";
      }
    });

    canvas.addEventListener("pointerup", function () {
      if (!dragState) return;
      var st = dragState;
      dragState = null;
      if (st.curStart === st.startMin && st.curDur === st.durMin) return;

      var kind = st.block.getAttribute("data-kind") || "";
      var id = st.block.getAttribute("data-id") || "";
      var orgId = st.block.getAttribute("data-org-id") || "";
      if (!id || !dayStr) return;

      st.block.setAttribute("data-start-min", String(st.curStart));
      st.block.setAttribute("data-dur-min", String(st.curDur));

      var startIso = minutesToIso(dayStr, st.curStart);
      var endIso = minutesToIso(dayStr, st.curStart + st.curDur);

      var url;
      var payload;
      if (kind === "time_entry") {
        url = "/api/v1/organizations/" + encodeURIComponent(orgId) + "/time-entries/" + encodeURIComponent(id);
        payload = { start: startIso, end: endIso };
      } else if (kind === "planned_task") {
        url = "/api/v1/organizations/" + encodeURIComponent(orgId) + "/tasks/" + encodeURIComponent(id) + "/schedule-block";
        payload = { scheduled_start: startIso, scheduled_end: endIso, schedule_pinned: true };
      } else {
        return;
      }

      fetch(url, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        credentials: "same-origin",
        body: JSON.stringify(payload),
      })
        .then(function (resp) {
          if (!resp.ok) {
            return resp.text().then(function (txt) {
              throw new Error(txt || "保存失败");
            });
          }
          showToast("时间块已更新");
          if (window.htmx) {
            window.htmx.trigger(document.body, "kejianSync");
          }
        })
        .catch(function (err) {
          showToast("更新失败：" + err.message);
          window.location.reload();
        });
    });
  }

  /* SSE 实时同步事件流 */
  function initSse() {
    var shell = document.getElementById("kejian-app");
    if (!shell || typeof window.EventSource !== "function") return;
    var badge = document.getElementById("sse-status");
    var es;
    try {
      es = new window.EventSource("/events");
    } catch (_err) {
      return;
    }
    es.onopen = function () {
      if (badge) {
        badge.textContent = "已连接";
        badge.className = "badge badge-ok";
      }
    };
    es.addEventListener("sync", function () {
      if (window.htmx) {
        window.htmx.trigger(document.body, "kejianSync");
      }
    });
    es.addEventListener("lagged", function () {
      if (window.htmx) {
        window.htmx.trigger(document.body, "kejianSync");
      }
    });
    es.onerror = function () {
      if (badge) {
        badge.textContent = "重连中";
        badge.className = "badge badge-warn";
      }
    };
  }

  /* 文件导入上传（读取原始字节发往 /api/v1/import?kind=...&dry_run=...，避免依赖 multipart feature） */
  function initImportForm() {
    var form = document.getElementById("kejian-import-form");
    if (!form) return;
    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      var kindEl = form.querySelector("[name='kind']");
      var dryEl = form.querySelector("[name='dry_run']");
      var fileEl = form.querySelector("[name='file']");
      var outEl = document.getElementById("kejian-import-result");
      var kind = kindEl ? kindEl.value : "";
      var dryRun = dryEl && dryEl.checked ? "true" : "false";
      var file = fileEl && fileEl.files ? fileEl.files[0] : null;
      if (!file) {
        showToast("请先选择导入文件");
        return;
      }
      var orgId = form.getAttribute("data-org-id") || "";
      var url =
        "/api/v1/import?organization_id=" +
        encodeURIComponent(orgId) +
        "&kind=" +
        encodeURIComponent(kind) +
        "&dry_run=" +
        encodeURIComponent(dryRun);
      file.arrayBuffer().then(function (buf) {
        return fetch(url, {
          method: "POST",
          headers: { "Content-Type": "application/octet-stream" },
          credentials: "same-origin",
          body: buf,
        });
      })
        .then(function (resp) {
          return resp.text().then(function (txt) {
            return { ok: resp.ok, status: resp.status, txt: txt };
          });
        })
        .then(function (res) {
          if (outEl) {
            outEl.textContent = res.txt;
            outEl.className = res.ok ? "alert alert-ok mono" : "alert alert-danger mono";
          }
          showToast(res.ok ? "导入完成" : "导入失败 (" + res.status + ")");
        })
        .catch(function (err) {
          showToast("导入请求出错：" + err.message);
        });
    });
  }

  /* 委托点击事件 */
  function initActions() {
    document.addEventListener("click", function (ev) {
      var target = ev.target;
      if (!target || !target.closest) return;
      var themeBtn = target.closest("[data-action='toggle-theme']");
      if (themeBtn) {
        ev.preventDefault();
        toggleTheme();
        return;
      }
      var asideBtn = target.closest("[data-action='toggle-aside']");
      if (asideBtn) {
        ev.preventDefault();
        toggleAside();
        return;
      }
      var copyBtn = target.closest("[data-copy]");
      if (copyBtn) {
        ev.preventDefault();
        copyText(copyBtn.getAttribute("data-copy") || "");
        return;
      }
      var printBtn = target.closest("[data-action='print']");
      if (printBtn) {
        ev.preventDefault();
        window.print();
      }
    });
  }

  initTheme();
  document.addEventListener("DOMContentLoaded", function () {
    initAside();
    initActions();
    initTimelineDrag();
    initSse();
    initImportForm();
  });
  document.addEventListener("htmx:afterSwap", function () {
    initTimelineDrag();
    initImportForm();
  });
})();
