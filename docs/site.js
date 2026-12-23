// Adds copy buttons to the command blocks. Everything else works without scripts.
for (const block of document.querySelectorAll("[data-copy]")) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "copy";
  button.textContent = "Copy";
  button.addEventListener("click", async () => {
    const lines = [...block.querySelectorAll("[data-c]")].map((line) => line.textContent);
    const text = lines.length ? lines.join("\n") : block.querySelector("pre").textContent;
    try {
      await navigator.clipboard.writeText(text.trim());
      button.textContent = "Copied";
    } catch {
      button.textContent = "Select and copy by hand";
    }
    setTimeout(() => (button.textContent = "Copy"), 1800);
  });
  block.append(button);
}
