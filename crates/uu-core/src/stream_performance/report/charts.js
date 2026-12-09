(() => {
  "use strict";
  const byId = (id) => document.getElementById(id);
  const data = JSON.parse(byId("observations").textContent);
  const { groups, metrics, samples, duration } = data;
  const lang = document.documentElement.lang;
  const fmt = new Intl.NumberFormat(lang, { maximumFractionDigits: 2 });
  const fine = new Intl.NumberFormat(lang, { maximumSignificantDigits: 3 });
  const display = (v) => (v > 0 && v < 0.01 ? fine : fmt).format(v);
  const timefmt = new Intl.DateTimeFormat(lang, {
    dateStyle: "medium",
    timeStyle: "medium",
  });
  document.querySelectorAll("time[data-epoch]").forEach((el) => {
    const date = new Date(Number(el.dataset.epoch));
    if (Number.isFinite(date.getTime())) {
      el.dateTime = date.toISOString();
      el.textContent = timefmt.format(date);
    }
  });
  const clock = (ms) => {
    const sec = Math.floor(ms / 1000),
      h = Math.floor(sec / 3600);
    const m = Math.floor(sec / 60) % 60,
      s = sec % 60;
    return (
      (h ? h + ":" + String(m).padStart(2, "0") : m) +
      ":" +
      String(s).padStart(2, "0")
    );
  };
  const graph = byId("graph"),
    inspect = byId("inspect"),
    slider = byId("scrub");
  const tabs = [...byId("tabs").querySelectorAll("button")];
  const styles = ["", "7 3", "2 3", "10 3 2 3", "4 2"];
  const ns = "http://www.w3.org/2000/svg";
  const element = (tag, attrs, parent) => {
    const n = document.createElementNS(ns, tag);
    for (const [k, v] of Object.entries(attrs)) n.setAttribute(k, String(v));
    parent.append(n);
    return n;
  };
  const usable = (v) => typeof v === "number" && Number.isFinite(v) && v >= 0;
  const hasData = (group) =>
    samples.some((sample) => group.some((i) => usable(sample[2][i])));
  let selected = Math.max(0, groups.findIndex(hasData)),
    index = Math.max(0, samples.length - 1);
  let axis, marker;
  const x = (t) => axis.left + (axis.span * t) / Math.max(duration, 1);
  function readout() {
    inspect.replaceChildren();
    const row = samples[index];
    if (!row) return;
    const current = document.createElement("time");
    current.textContent = clock(row[0]);
    inspect.append(current);
    slider.value = String(index);
    slider.setAttribute("aria-valuetext", current.textContent);
    for (const [color, i] of groups[selected].entries()) {
      const item = document.createElement("span"),
        swatch = document.createElement("i");
      item.className = "readout";
      swatch.className = "color-" + color;
      item.append(
        swatch,
        metrics[i][0] +
          "  " +
          (usable(row[2][i]) ? display(row[2][i]) + " " + metrics[i][1] : "—"),
      );
      inspect.append(item);
    }
    if (marker) {
      marker.setAttribute("x1", x(row[0]));
      marker.setAttribute("x2", x(row[0]));
    }
  }
  function draw() {
    const group = groups[selected];
    tabs.forEach((b, i) =>
      b.setAttribute("aria-pressed", String(i === selected)),
    );
    graph.replaceChildren();
    const width = Math.max(
      220,
      Math.round(graph.getBoundingClientRect().width),
    );
    const height = Math.max(
      150,
      Math.round(graph.getBoundingClientRect().height),
    );
    axis = { left: 46, span: width - 60, top: 12, base: height - 26 };
    graph.setAttribute("viewBox", "0 0 " + width + " " + height);
    let maximum = 0;
    for (const sample of samples)
      for (const i of group)
        if (usable(sample[2][i])) maximum = Math.max(maximum, sample[2][i]);
    const rough = (maximum || 1) / 3,
      pow = 10 ** Math.floor(Math.log10(rough));
    const step = [1, 2, 2.5, 5, 10].find((v) => v * pow >= rough) * pow;
    const top = Math.max(step, Math.ceil(maximum / step) * step);
    const y = (v) => axis.base - ((axis.base - axis.top) * v) / top;
    const text = (x, y, value, anchor) => {
      element("text", { x, y, "text-anchor": anchor }, graph).textContent =
        value;
    };
    for (let tick = 0; tick <= Math.round(top / step); tick++) {
      const v = tick * step,
        yy = y(v);
      element(
        "line",
        { x1: axis.left, x2: width - 14, y1: yy, y2: yy, class: "gridline" },
        graph,
      );
      text(axis.left - 8, yy + 4, display(v), "end");
    }
    const ticks = width < 480 ? 2 : 4;
    for (let i = 0; i <= ticks; i++) {
      const t = (duration * i) / ticks;
      text(
        x(t),
        height - 5,
        clock(t),
        i === 0 ? "start" : i === ticks ? "end" : "middle",
      );
      if (duration === 0) break;
    }
    for (const [color, i] of group.entries()) {
      let previous = null,
        path = "";
      for (const [ms, segment, values, breakBefore] of samples) {
        if ((breakBefore & (1 << i)) !== 0) previous = null;
        const value = values[i];
        if (!usable(value)) {
          previous = null;
          continue;
        }
        path +=
          (segment === previous ? "L" : "M") +
          x(ms).toFixed(2) +
          " " +
          y(value).toFixed(2);
        // A zero-length rounded stroke keeps a solitary observation visible.
        if (segment !== previous) path += "h0.01";
        previous = segment;
      }
      if (path)
        element(
          "path",
          {
            d: path,
            class: "trace stroke-" + color,
            "stroke-dasharray": styles[color],
          },
          graph,
        );
    }
    marker = null;
    if (samples.length)
      marker = element(
        "line",
        { y1: axis.top, y2: axis.base, class: "cursor" },
        graph,
      );
    byId("chart-unit").textContent = metrics[group[0]][1];
    byId("missing").hidden = hasData(group);
    readout();
  }
  graph.addEventListener("pointerdown", locate);
  graph.addEventListener("pointermove", (e) => {
    if (e.pointerType === "mouse" || e.buttons) locate(e);
  });
  function locate(e) {
    if (!samples.length) return;
    const t =
      ((e.clientX - graph.getBoundingClientRect().left - axis.left) *
        Math.max(duration, 1)) /
      axis.span;
    let lo = 0,
      hi = samples.length - 1;
    while (lo < hi) {
      const mid = Math.floor((lo + hi) / 2);
      if (samples[mid][0] < t) lo = mid + 1;
      else hi = mid;
    }
    index =
      lo > 0 && t - samples[lo - 1][0] <= samples[lo][0] - t ? lo - 1 : lo;
    readout();
  }
  slider.max = String(Math.max(0, samples.length - 1));
  slider.disabled = samples.length < 2;
  slider.addEventListener("input", () => {
    index = Number(slider.value);
    readout();
  });
  tabs.forEach((b, i) =>
    b.addEventListener("click", () => {
      selected = i;
      draw();
    }),
  );
  draw();
  if (window.ResizeObserver) new ResizeObserver(draw).observe(graph);
})();
