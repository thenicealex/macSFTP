(function () {
  const themeKey = "macsftp-prototype-theme";
  const viewportKey = "macsftp-prototype-viewport";

  function currentTheme() {
    return document.documentElement.getAttribute("data-theme") === "dark" ? "dark" : "light";
  }

  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    try {
      localStorage.setItem(themeKey, theme);
    } catch (error) {
      console.warn("Could not persist prototype theme.", error);
    }
    document.querySelectorAll("[data-theme-toggle]").forEach(function (button) {
      button.setAttribute("aria-pressed", String(theme === "dark"));
      button.textContent = theme === "dark" ? "Dark" : "Light";
    });
  }

  function applyViewport(viewport) {
    document.querySelectorAll("[data-window-frame]").forEach(function (frame) {
      frame.setAttribute("data-viewport", viewport);
    });
    document.querySelectorAll("[data-viewport-toggle]").forEach(function (button) {
      const value = button.getAttribute("data-viewport-toggle");
      button.setAttribute("aria-pressed", String(value === viewport));
    });
    try {
      localStorage.setItem(viewportKey, viewport);
    } catch (error) {
      console.warn("Could not persist prototype viewport.", error);
    }
  }

  function storedValue(key, fallback) {
    try {
      return localStorage.getItem(key) || fallback;
    } catch (error) {
      console.warn("Could not read prototype preference.", error);
      return fallback;
    }
  }

  const initialTheme = storedValue(
    themeKey,
    window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"
  );
  const initialViewport = storedValue(viewportKey, "compact");

  applyTheme(initialTheme);
  applyViewport(initialViewport);

  document.querySelectorAll("[data-theme-toggle]").forEach(function (button) {
    button.addEventListener("click", function () {
      applyTheme(currentTheme() === "dark" ? "light" : "dark");
    });
  });

  document.querySelectorAll("[data-viewport-toggle]").forEach(function (button) {
    button.addEventListener("click", function () {
      applyViewport(button.getAttribute("data-viewport-toggle"));
    });
  });
})();
