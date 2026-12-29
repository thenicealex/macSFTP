"use client";

import { useEffect } from "react";

export default function Motion() {
  useEffect(() => {
    const nav = document.querySelector(".site-nav");
    const updateNav = () => {
      if (!nav) return;
      nav.classList.toggle("is-scrolled", window.scrollY > 12);
    };
    window.addEventListener("scroll", updateNav, { passive: true });
    updateNav();

    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    if (reduced.matches) {
      return () => {
        window.removeEventListener("scroll", updateNav);
      };
    }

    const elements = document.querySelectorAll("[data-reveal]");
    const observer = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (entry.isIntersecting) {
            entry.target.classList.add("is-visible");
            observer.unobserve(entry.target);
          }
        });
      },
      { threshold: 0.1 },
    );

    elements.forEach((element) => observer.observe(element));
    document.documentElement.classList.add("motion-ready");

    return () => {
      observer.disconnect();
      window.removeEventListener("scroll", updateNav);
      document.documentElement.classList.remove("motion-ready");
    };
  }, []);

  return null;
}
