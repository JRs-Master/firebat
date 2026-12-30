#!/bin/bash
# Prepares a small Ubuntu server (x86_64) as the browser server. Safe to run again.
#   sudo bash remote-setup.sh <firebat server ip> "<public key line of the firebat server>"
# The key can do one thing: run remote.py. The browser account has no shell login, no sudo, and cannot
# reach private addresses or the cloud metadata service, whatever page it is told to open.
set -euo pipefail
cd "$(dirname "$0")"
FROM="${1:?firebat server ip}"; KEY="${2:?public key}"
export DEBIAN_FRONTEND=noninteractive
command -v google-chrome >/dev/null || { echo "install google-chrome-stable first"; exit 1; }
apt-get install -y -q python3-venv nftables fonts-noto-cjk fonts-noto-color-emoji >/dev/null
id browser >/dev/null 2>&1 || useradd --system --create-home --home-dir /srv/browser --shell /bin/sh browser
install -d -o browser -g browser -m 700 /srv/browser/state
[ -x /srv/browser/venv/bin/python ] || python3 -m venv /srv/browser/venv
/srv/browser/venv/bin/pip install -q "playwright==1.66.1"
install -m 644 remote.py /srv/browser/remote.py
cat > /srv/browser/run <<'R'
#!/bin/sh
export HOME=/srv/browser TZ=Asia/Seoul LANG=C.UTF-8
exec timeout -k 5 150 /srv/browser/venv/bin/python /srv/browser/remote.py
R
chmod 755 /srv/browser/run
install -d -o root -g browser -m 750 /srv/browser/.ssh
printf 'restrict,from="%s",command="/srv/browser/run" %s\n' "$FROM" "$KEY" > /srv/browser/.ssh/authorized_keys
chown root:browser /srv/browser/.ssh/authorized_keys; chmod 640 /srv/browser/.ssh/authorized_keys

cat > /etc/browser-egress.nft <<R
table inet browser_egress
delete table inet browser_egress
table inet browser_egress {
	chain out {
		type filter hook output priority 0; policy accept;
		meta skuid != $(id -u browser) accept
		ip daddr 127.0.0.53 meta l4proto { tcp, udp } th dport 53 accept
		ct state established,related accept
		ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16 } reject
		ip6 daddr { ::1, fc00::/7, fe80::/10 } reject
	}
}
R
cat > /etc/systemd/system/browser-egress.service <<'R'
[Unit]
Description=keep the browser account off private addresses
Before=ssh.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/nft -f /etc/browser-egress.nft

[Install]
WantedBy=multi-user.target
R
systemctl daemon-reload; systemctl enable -q browser-egress; systemctl restart browser-egress
echo "ready: $(google-chrome --version)"
