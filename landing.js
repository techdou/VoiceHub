const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
const tabs = document.querySelector("[data-preview-tabs]");
const previewPanels = new Map(
  [...document.querySelectorAll("[data-preview-panel]")].map((panel) => [panel.id, panel]),
);

if (tabs) {
  const choices = [...tabs.querySelectorAll('[role="tab"]')];
  const panels = choices.map((tab) => previewPanels.get(tab.getAttribute("aria-controls")));

  function selectPreview(selected, { animate = false, focus = false } = {}) {
    choices.forEach((tab, index) => {
      const active = index === selected;
      tab.setAttribute("aria-selected", String(active));
      tab.tabIndex = active ? 0 : -1;
      panels[index].hidden = !active;
    });

    if (focus) choices[selected].focus();
    if (animate && !reducedMotion.matches && typeof panels[selected].animate === "function") {
      panels[selected].animate(
        [{ opacity: 0.72, transform: "translateY(5px)" }, { opacity: 1, transform: "translateY(0)" }],
        { duration: 250, easing: "cubic-bezier(.22, .7, .24, 1)" },
      );
    }
  }

  if (choices.length && panels.every(Boolean)) {
    panels.forEach((panel, index) => {
      panel.setAttribute("role", "tabpanel");
      panel.setAttribute("aria-labelledby", choices[index].id);
      panel.tabIndex = 0;
    });
    selectPreview(0);
    tabs.hidden = false;

    tabs.addEventListener("click", (event) => {
      const index = choices.indexOf(event.target.closest('[role="tab"]'));
      if (index >= 0) selectPreview(index, { animate: true });
    });

    tabs.addEventListener("keydown", (event) => {
      const current = choices.indexOf(event.target);
      if (current < 0) return;

      let next;
      switch (event.key) {
        case "ArrowLeft": next = (current + choices.length - 1) % choices.length; break;
        case "ArrowRight": next = (current + 1) % choices.length; break;
        case "Home": next = 0; break;
        case "End": next = choices.length - 1; break;
        default: return;
      }
      event.preventDefault();
      selectPreview(next, { animate: true, focus: true });
    });
  }
}

if ("IntersectionObserver" in window && "animate" in Element.prototype) {
  const reveal = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      if (!entry.isIntersecting) continue;
      reveal.unobserve(entry.target);
      if (reducedMotion.matches) continue;

      entry.target.animate(
        [{ opacity: 0.82, transform: "translateY(13px)" }, { opacity: 1, transform: "translateY(0)" }],
        { duration: 460, easing: "cubic-bezier(.22, .7, .24, 1)" },
      );
    }
  }, { threshold: 0.08 });
  document.querySelectorAll("[data-reveal]").forEach((element) => reveal.observe(element));
}
