(function () {
  var root = document.documentElement;
  function load(k) { try { return localStorage.getItem(k); } catch (e) { return null; } }
  function save(k, v) { try { localStorage.setItem(k, v); } catch (e) {} }
  function each(sel, fn) { Array.prototype.forEach.call(document.querySelectorAll(sel), fn); }

  /* tabs (install methods) */
  function tabsOf(tab) { return Array.prototype.slice.call(tab.parentNode.querySelectorAll('[role="tab"]')); }
  function select(tab) {
    tabsOf(tab).forEach(function (t) {
      var on = t === tab, id = t.getAttribute("aria-controls");
      t.setAttribute("aria-selected", on ? "true" : "false");
      t.tabIndex = on ? 0 : -1;
      document.getElementById(id).hidden = !on;
    });
  }
  each('[role="tablist"]', function (list) {
    select(list.querySelector('[aria-selected="true"]'));
  });
  each('[role="tab"]', function (t) {
    t.addEventListener("click", function () { select(t); });
    t.addEventListener("keydown", function (e) {
      var d = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
      if (!d) return;
      var tabs = tabsOf(t), n = tabs[(tabs.indexOf(t) + d + tabs.length) % tabs.length];
      select(n); n.focus(); e.preventDefault();
    });
  });
  var win = document.getElementById("tab-win");
  if (win && /Windows/.test(navigator.userAgent || "")) select(win);

  /* the guide: one switch, Desktop, Android or Command line, for the whole page.
     The desktop app is for Linux, so Mac and Windows start on the command line.
     The choice is remembered. */
  root.classList.add("js");
  function mode(m) {
    each("[data-mode]", function (e) { e.hidden = e.getAttribute("data-mode").split(" ").indexOf(m) < 0; });
    each("[data-set]", function (b) { b.setAttribute("aria-pressed", b.getAttribute("data-set") === m ? "true" : "false"); });
  }
  each(".switch", function (s) {
    s.hidden = false;
    var m = load("nc-mode");
    mode(/^(app|android|cli)$/.test(m) ? m : /Android/.test(navigator.userAgent || "") ? "android" : /Windows|Macintosh|FreeBSD/.test(navigator.userAgent || "") ? "cli" : "app");
  });
  each("[data-set]", function (b) {
    b.addEventListener("click", function () { mode(b.getAttribute("data-set")); save("nc-mode", b.getAttribute("data-set")); });
  });

  /* a link to a question opens it, before the browser scrolls on a click,
     and with our own scroll on load and on back or forward */
  function reveal(hash) {
    var el = hash.length > 1 && document.getElementById(hash.slice(1));
    var q = el && el.closest("details");
    if (q) q.open = true;
    return el || null;
  }
  function follow() { var el = reveal(location.hash); if (el) el.scrollIntoView(); }
  each('a[href^="#"]', function (a) {
    a.addEventListener("click", function () { reveal(a.getAttribute("href")); });
  });
  window.addEventListener("hashchange", follow);

  /* copy buttons */
  each(".snippet button", function (b) {
    b.addEventListener("click", function () {
      var pre = b.parentNode.querySelector("pre");
      function done(t) { b.textContent = t; setTimeout(function () { b.textContent = "copy"; }, 1600); }
      function fallback() {
        var r = document.createRange(); r.selectNodeContents(pre);
        var s = window.getSelection(); s.removeAllRanges(); s.addRange(r); done("selected");
      }
      try { navigator.clipboard.writeText(pre.textContent).then(function () { done("copied"); }, fallback); }
      catch (e) { fallback(); }
    });
  });

  /* after the tabs, so the page has its final height */
  follow();

  /* guide: fill in your server's address everywhere */
  var ip = document.getElementById("in-ip");
  if (!ip) return;
  var DEF_IP = "203.0.113.10";
  var targets = Array.prototype.slice.call(document.querySelectorAll(".steps pre, .steps code"));
  targets.forEach(function (el) { el.setAttribute("data-orig", el.textContent); });
  function render() {
    var a = ip.value.trim() || DEF_IP;
    targets.forEach(function (el) {
      var orig = el.getAttribute("data-orig");
      if (orig.indexOf(DEF_IP) < 0) return;
      el.textContent = "";
      orig.split(/(203\.0\.113\.10)/).forEach(function (part) {
        if (part === DEF_IP) {
          var m = document.createElement("mark"); m.className = "ph"; m.textContent = a; el.appendChild(m);
        } else if (part) el.appendChild(document.createTextNode(part));
      });
    });
    save("nc-ip", ip.value);
  }
  ip.value = load("nc-ip") || "";
  ip.addEventListener("input", render);
  render();
})();
