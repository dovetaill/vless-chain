import QRCode from "qrcode";

const qr = document.querySelector<HTMLElement>("#subscription-qr")!;
const url = qr.dataset.url!;
QRCode.toString(url, { type: "svg", width: 232, margin: 4 })
  .then((svg) => {
    const image = new Image();
    image.alt = "订阅地址二维码";
    image.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
    qr.replaceChildren(image);
  })
  .catch(() => { qr.textContent = "二维码生成失败，请复制订阅地址。"; });

document.getElementById("copy-url")!.addEventListener("click", async () => {
  const status = document.getElementById("copy-status")!;
  const address = document.querySelector<HTMLInputElement>("#subscription-url")!;
  try {
    if (navigator.clipboard) await navigator.clipboard.writeText(url);
    else {
      address.select();
      if (!document.execCommand("copy")) throw new Error("浏览器未允许复制");
    }
    status.textContent = "已复制";
  } catch {
    address.select();
    status.textContent = "已选中订阅地址，请手动复制。";
  }
});
