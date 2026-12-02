# Unraid installation

ShortCircuit runs in one container on `linux/amd64`. Docker Manager pulls `ghcr.io/buffer379x/shortcircuit:1.1.0` and creates a persistent Docker volume on first start. The image uses UID and GID 10001, public port 8080, and admin port 8081. [Download the template](https://github.com/Buffer379x/shortcircuit/releases/download/v1.1.0/my-shortcircuit.xml) · [Docker icon](../assets/branding/unraid-docker.png) · [SVG favicon](../assets/branding/favicon.svg) · [PNG favicon](../assets/branding/favicon.png)

## Install with Docker Manager

1. Copy `my-shortcircuit.xml` to `/boot/config/plugins/dockerMan/templates-user/` using the Unraid file manager or an existing flash share. In **Docker → Add Container**, select the `shortcircuit` user template. [Unraid templates](https://docs.unraid.net/community-applications/)
2. For Nginx Proxy Manager, select a dedicated Docker network that holds only the proxy and ShortCircuit (see [Network isolation](#network-isolation)) and remove both `--publish` entries from **Extra Parameters**. Set **Admin origin** and **WebUI** to your exact HTTPS admin URL, and **Public hosts** to your redirect hostnames. Limit the admin hostname to your LAN or VPN. If the container has its own LAN IP, follow the next section instead. [Proxy host configuration](REVERSE_PROXY.md)
3. Click **Apply**. Docker Manager downloads the image and starts the container. Follow the first sign-in steps below.

For a tunnel-only install, keep the IPv4 loopback bindings. Use Docker Engine 28.0.0 or newer with these bindings. Forward the two ports from your client with an SSH tunnel, then open `http://localhost:8081`. The loopback bindings only keep the ports off the host's network interfaces: every container on the same Docker network, including the default `bridge`, still reaches both ports directly. Select a dedicated network when other containers run on the host. [Docker port publishing](https://docs.docker.com/engine/network/port-publishing/)

~~~sh
ssh -N -L 8081:127.0.0.1:8081 -L 8080:127.0.0.1:8080 root@unraid
~~~

## Use a fixed LAN IP

1. In the Unraid container editor, keep the custom network and assigned IP. In **Advanced View**, remove both `--publish` entries from **Extra Parameters**. Retain the existing `/data` mount.
2. In Nginx Proxy Manager, add a proxy host for your private admin hostname. Set the forward scheme to `http`, the forward IP to the container's assigned IP, and the forward port to `8081`. Assign a valid TLS certificate and restrict the hostname to your LAN or VPN. The admin hostname should resolve to the proxy.
3. In Unraid, set **Admin origin** and **WebUI** to the exact browser address, such as `https://shortcircuit.example.com`. Apply the changes and open that address. For public redirects, forward the public hostname to port `8080` and include the hostname in **Public hosts**.

Plain HTTP in **Admin origin** is allowed only for loopback addresses. An `http://` LAN address there causes startup to fail with `ADMIN_ORIGIN requires HTTPS outside loopback`. The default `http://localhost:8081` is for local or tunneled access. From a LAN client, `http://<container-ip>:8081/readyz` tests the backend connection without opening the admin interface. If the proxy returns `502`, check whether it can reach the custom network. A shared user-defined Docker bridge is an alternative when the proxy cannot reach the LAN IP. [Unraid container networking](https://docs.unraid.net/unraid-os/using-unraid-to/run-docker-containers/managing-and-customizing-containers/) · [Proxy host configuration](REVERSE_PROXY.md)

## Network isolation

Docker lets every container on a network reach the others' ports, regardless of `--publish`. A container on the same network as ShortCircuit can therefore reach the admin listener and the public listener directly. It bypasses the proxy's access lists, TLS, and request buffering. The application still requires authentication, but the exposure is unnecessary. Give ShortCircuit a network of its own:

1. In **Settings › Docker**, enable **Preserve user defined networks** (stop the Docker service to change it).
2. On the Unraid console, create a small network:

   ~~~sh
   docker network create --driver bridge --subnet 172.31.53.0/29 --gateway 172.31.53.1 sc-proxy
   ~~~

   In the Nginx Proxy Manager container editor, select **Network type** `sc-proxy` and the fixed IP `172.31.53.2`, and keep its published ports for 80 and 443. Unraid keeps this setting when it updates or re-creates the container. If NPM must stay on another network as well, attach it with `docker network connect --ip 172.31.53.2 sc-proxy <npm-container>` instead, and repeat that command after every NPM update, for example with a User Scripts entry at array start: Unraid does not re-apply a manual `docker network connect`, and the proxy then cannot reach ShortCircuit.

3. In the ShortCircuit container editor, select **Network type** `sc-proxy`, set the fixed IP `172.31.53.3`, remove both `--publish` entries, and set `TRUSTED_PROXIES=172.31.53.2`.
4. In Nginx Proxy Manager, forward the public host to `http://172.31.53.3:8080` and the admin host to `http://172.31.53.3:8081`.
5. Verify from a container on another network that `curl --max-time 5 http://172.31.53.3:8081/readyz` fails.

The template's **Extra Parameters** limit the container to 256 processes and threads, far more than the service starts, set the open-file limit to 65,536, which covers both listener budgets, and rotate the container log at 10 MB with three files, using the `json-file` driver. A container created from an older template has none of these; add them to **Extra Parameters**:

~~~text
--pids-limit=256 --ulimit=nofile=65536:65536 --log-driver=json-file --log-opt=max-size=10m --log-opt=max-file=3
~~~

A memory ceiling is not set by default, because the right value depends on the host. 512 MiB leaves room for two password checks, preview decoding, and SQLite; to apply it, add `--memory=512m --memory-swap=512m`. If the container reaches the ceiling, the kernel stops it and Docker restarts it.

If you turn on health checks, title lookup, preview images, or notifications, ShortCircuit refuses private and local addresses by itself. A host firewall rule that allows the container only internet traffic on ports 80 and 443 also covers addresses that look public but stay inside your network, such as your LAN's IPv6 prefix or your router's own WAN address.

## First sign-in

1. Open the admin HTTPS hostname from your LAN or VPN, or use the loopback address through your tunnel.
2. After the container starts, click its icon in the Docker tab and open **Console**. Run `shortcircuit setup-token`. Enter the one-time token, username, and password in the setup form.
3. Open **Domains** to configure canonical origins and fallbacks. Preserve the hostname and case-sensitive slug when recreating an existing address.
4. Open **Analytics** to choose collection and retention. Take a verified backup after setup.

## Persistent storage and updates

The named volume `shortcircuit-data` persists across container replacement. It resides in Docker's data store. Export a verified backup outside that store before recreating it. Use a separate volume name if you install a second ShortCircuit instance. [Docker volumes](https://docs.docker.com/engine/storage/volumes/) · [Backup and restore](BACKUP_RESTORE.md)

For a new appdata bind mount, remove `--volume=shortcircuit-data:/data` and add a path mapping to `/data`. Use a local pool directory writable by UID/GID 10001. [Unraid shares](https://docs.unraid.net/unraid-os/using-unraid-to/manage-storage/shares/) · [SQLite WAL](https://www.sqlite.org/wal.html)

To upgrade from 1.0.0, a 0.9.0 preview, 0.8.0-preview.3, or an earlier preview, download a verified backup on **System › Backups** and copy it outside the Docker data store. Note the current image digest. In Docker Manager, edit the existing container, set **Repository** to `ghcr.io/buffer379x/shortcircuit:1.1.0`, and click **Apply**. Keep the existing `/data` mount, network and any fixed IP, public hostnames, and admin origin. Startup first writes a verified snapshot to `/data/backups/pre-upgrade` and then migrates the schema to version 32 (from 30 on 1.0.0, from 29 on a 0.9.0 preview, from 24 on 0.8, or from 11 on 0.6.0-preview.2). Read the [1.1.0 upgrade notes](../CHANGELOG.md#110) for changed API statuses. API clients that create keys must send `current_password` from 1.0.0 on; see the [1.0.0 notes](../CHANGELOG.md#100). Health checks, title lookup, the backup schedule, and notifications keep the values of your container variables until you save them in **Settings › Operations**; after that the saved values apply, and you can remove the variables.

From 0.9.0 on, a release also restores backups from older releases back to 0.6.0-preview.1 and upgrades them to its own schema when the restore takes effect. 1.0.0 added migration 30 and 1.1.0 adds migrations 31 and 32, so a rollback to 1.0.0, a 0.9.0 preview, or 0.8 cannot reuse the volume: stop the container and restore the pre-upgrade snapshot from `/data/backups/pre-upgrade`, or your own backup, with the noted older image into a separate data volume, as described in [Release verification](RELEASE_VERIFICATION.md#rollback). For rollback to 0.8.0-preview.2, 0.8.0-preview.1, or 0.7.0-preview.1 from 0.8.0-preview.3, set **Repository** back to the noted digest; all of them use schema 24, so the volume stays usable. For a rollback to 0.6.0-preview.2, follow [Release verification](RELEASE_VERIFICATION.md#rollback): restore the pre-upgrade snapshot into a separate data volume with that image, because it refuses an upgraded volume. Verify the restored container and its links before moving traffic to it. [Backup and rollback](BACKUP_RESTORE.md)

## Configuration

| Setting | Current behavior |
| --- | --- |
| `DATA_DIR` | Persistent directory. The image uses `/data`. |
| `SQLITE_TMPDIR` | SQLite temporary files. The image after preview.2 sets `/data/tmp`, because the root filesystem is read-only. Keep the default unless `/data` moves. |
| `PUBLIC_BIND` and `ADMIN_BIND` | Container listener addresses. The default binds are `0.0.0.0:8080` and `0.0.0.0:8081`. |
| `PUBLIC_HOSTS` | Comma-separated public hostnames. The first active host is the default for new links. |
| `ADMIN_ORIGIN` | Exact external origin for administration. Use HTTPS outside loopback. |
| `LOG_LEVEL` | Default `info`. |
| `SHORTCODE_LENGTH` | Generated shortcode length from 8 to 32. Defaults to 10. Added after preview.2. |
| `SQLITE_BUSY_TIMEOUT_MS` | SQLite writer wait in milliseconds from 1 to 10,000. Defaults to 2,000. |
| `TRUSTED_PROXIES` | Comma-separated IP addresses (or CIDR networks) of trusted proxies. Empty by default. Enter only the proxy's exact address. A network range trusts every container in it. |
| `MONITOR_ENABLED` | Start value for **Allow health checks** in Settings › Operations. Defaults to `false`. |
| `MONITOR_INTERVAL_HOURS` | Start value for the stable interval, 1–720 hours. Defaults to 24. |
| `MONITOR_PRIORITY_HOURS` | Start value for the priority interval. Defaults to 6 hours or the regular interval if shorter. |
| `MONITOR_WEBHOOK_URL_FILE` | Alias for `NOTIFICATION_WEBHOOK_URL_FILE` that selects only link-health events. Use this or `MONITOR_WEBHOOK_URL`, not both, and not together with `NOTIFICATION_WEBHOOK_URL`. |
| `NOTIFICATION_WEBHOOK_URL_FILE` | Read-only file with the HTTPS notification webhook URL. Setting it, or `NOTIFICATION_WEBHOOK_URL`, activates notifications until a webhook is saved in Settings › Operations. Added after preview.2. |
| `NOTIFICATION_EVENTS` | Comma-separated event kinds: `link_health`, `link_expiring`, `link_expired`, `click_milestone`, `backup_failed`, `job_failed`, `storage_low`, `security`, `key_expiring`, `sign_in`. Defaults to all kinds except `sign_in`, and except `click_milestone` unless milestones are set. Start value. |
| `NOTIFICATION_CLICK_MILESTONES` | Up to 10 redirect counts, for example `100,1000`. Empty by default. Start value. |
| `NOTIFICATION_EXPIRY_NOTICE_HOURS` | Hours before an expiry for `link_expiring`, 1–720. Defaults to 24. Start value. |
| `NOTIFICATION_WEBHOOK_AUTHORIZATION_FILE` | Optional read-only file with an `Authorization` header value for the webhook. Start value. |
| `NOTIFICATION_CONNECTOR_ORIGIN`, `NOTIFICATION_CONNECTOR_NETWORKS`, `NOTIFICATION_CONNECTOR_CA_FILE` | Optional internal connector: the exact HTTPS origin, permitted CIDR ranges inside 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, or fc00::/7, and an optional PEM CA file. Required only for a receiver on a private network. Environment-only: the interface cannot change it. |
| `OUTBOUND_DENY_NETWORKS` | Optional. Up to 64 comma-separated IP addresses or CIDR ranges that health checks, title lookups, preview images, and webhooks never reach, for example your router's WAN address for hairpin NAT. Empty by default. The container's own networks and gateways are refused automatically, read again every minute, and the startup log lists them. Environment-only. [Outbound requests](SECURITY.md#outbound-requests-and-ssrf-prevention) |
| `TITLE_LOOKUP_ENABLED` | Start value for **Allow title lookup** in Settings › Operations. Defaults to `false`. Added after preview.2. |
| `PREVIEW_IMAGES_ENABLED` | Start value for **Fetch preview images** in Settings › Operations. Defaults to `false`, and previews also need title lookup. Added in 0.9.0. |
| `BACKUP_INTERVAL_HOURS` and `BACKUP_KEEP` | Start values for the backup interval (0–720 hours, 0 is off) and the number of scheduled copies to keep (1–365). Since 0.9.0 the template no longer sets them, and the built-in defaults are daily and 7, the values the template used to set. An existing container keeps the variables it already has. |

Health checks, title lookup and preview images, scheduled backups, and notifications are set in **Settings › Operations**. The variables marked as start values apply only while nothing is saved there; a value saved in the interface takes precedence, and **Reset to container value** returns to the variable. The page and System show where each value comes from. Hosts, the admin origin, trusted proxies, rate limits, listener addresses, the log level, and the notification connector stay variables.


Settings marked as added after preview.2, and the monitor, notification, title lookup, and proxy settings, apply to source builds after preview.2. The published preview.2 image ignores them. [Monitoring and rate limits](SECURITY.md#implemented-outbound-monitoring-policy)

## Storage, proxy, and ports

- **Keep data outside `docker.img`.** The template stores `/data`, every backup, and every rollback copy in the named volume `shortcircuit-data` inside Docker's data store. Recreating `docker.img` deletes all of them. Map `/data` to a local appdata path such as `/mnt/<pool>/appdata/shortcircuit` owned by UID and GID 10001, or copy backups from `/data/backups` to other storage regularly. Scheduled backups run daily by default; change them in Settings › Operations.
- **Trust the proxy, and only the proxy.** Behind Nginx Proxy Manager, set `TRUSTED_PROXIES` to the exact address ShortCircuit sees for the proxy: NPM's fixed IP on the dedicated network, or the Unraid host address when NPM runs in host mode. Without it, every client shares the proxy's rate-limit budget for sign-in and protected links. Never enter a whole Docker network: every other container in that network could then send its own `X-Forwarded-For` header and choose the client address that rate limits use.
- **Changed ports.** If you publish other host ports, set **Admin origin** and **WebUI** to the same address, and set the domain origin on **Domains**, so copied and QR short URLs use the published port.

- **Admin page says the administration isn't available at this address.** The browser address must match **Admin origin** exactly, including `localhost` versus `127.0.0.1` and the port. The log records the first mismatched request with the expected origin.

Since 0.7.0-preview.1 the template enables daily scheduled backups and offers the **Trusted proxies** field. It keeps the Docker volume by default, because a new appdata directory is owned by `nobody:users` and the container runs as UID 10001.
