# 反向代理与 HTTPS

应用只提供 HTTP，TLS 必须在前端终止。反向代理需透传 `Range` 请求头并关闭响应缓冲，否则大文件会退化为等待完整响应后才开始播放。前置凭据见[通用准备](README.md#通用准备)。

## Nginx

```nginx
server {
    listen 80;
    server_name files.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl http2;
    server_name files.example.com;

    ssl_certificate     /etc/letsencrypt/live/files.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/files.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

证书可用 `certbot --nginx -d files.example.com` 申请。完成后设置 `PUBLIC_URL=https://files.example.com`。

## Caddy

Caddy 会自动申请证书，对流式响应更友好：

```caddyfile
files.example.com {
    reverse_proxy 127.0.0.1:8080 {
        flush_interval -1
    }
}
```

## Cloudflare Tunnel

不想开放入站端口时使用：

```sh
# 临时隧道：域名每次变化，需要同步更新 PUBLIC_URL
cloudflared tunnel --url http://127.0.0.1:8080

# 命名隧道 + 自有域名（推荐）
cloudflared tunnel create tgfsb
cloudflared tunnel route dns tgfsb files.example.com
cloudflared tunnel run tgfsb
```

命名隧道配置示例：

```yaml
tunnel: tgfsb
credentials-file: /root/.cloudflared/<tunnel-id>.json
ingress:
  - hostname: files.example.com
    service: http://127.0.0.1:8080
  - service: http_status:404
```

此时 `PUBLIC_URL=https://files.example.com`。

> Cloudflare 免费套餐对单个响应体有大小限制，超大文件中转可能被截断；大文件场景建议直连或使用 Nginx/Caddy。

## 直连 IP

```env
PUBLIC_URL=http://203.0.113.10:8080
```

需要放行端口。纯 HTTP 下链接可被中间人查看，仅建议内网或测试使用。

## 内网部署

`PUBLIC_URL` 填内网可达地址（如 `http://192.168.1.10:8080`），客户端需在同一网络或通过 VPN 访问。

## 相关文档

- 部署方式：[文档索引](README.md)
- 代理后面的验收：[部署验收](operations.md#部署验收)
- 播放卡顿排查：[故障排查](troubleshooting.md)