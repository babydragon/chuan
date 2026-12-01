#!/usr/bin/env bash
# chuan（川）安装脚本
#
# 两种用法：
#   1) 从 release 一键装（推荐）：
#        curl -fsSL https://github.com/<owner>/chuan/releases/latest/download/install.sh | sudo bash
#      或下载 tar 包解开后：sudo ./install.sh
#   2) 从仓库目录装（开发用，自动用 target/release/chuan）：
#        sudo deploy/install.sh
#
# 选项：
#   --no-enable   只安装文件，不 systemctl enable/--now
#   --dry-run     只打印要做什么
#   --proxy URL   下载走代理（也认 CHUAN_PROXY / https_proxy / http_proxy）
#   --with-opentunnel   安装可选的 OpenTunnel CLI（默认不装；不装不影响 chuan）
#   --opentunnel-bin P  使用指定的 opentunnel 二进制（隐含 --with-opentunnel）
#   --bootstrap-oauth-tunnel  安装后创建 tunnel/证书（隐含 --with-opentunnel；
#                             需要出网，可能等 1–2 分钟；失败不阻断主安装）
#
# 环境变量：
#   CHUAN_VERSION   指定版本（默认 latest，可写 v0.1.0）
#   CHUAN_REPO      覆盖仓库（默认 owner/repo 见下）
#   CHUAN_BASE_URL  覆盖下载源（默认 https://github.com，可换镜像）
#   BIN_SRC         直接指定二进制路径
#   CHUAN_USER      服务用户名（默认 chuan）
#   CHUAN_GROUP     服务组名（默认 chuan）
#   CHUAN_ROOT      安装根（默认空=真实系统）；打包/测试时指向临时目录
#
# 幂等：可以反复执行。新装会创建目录，已有安装会**校正**目录与凭据文件权限。
set -euo pipefail

REPO="${CHUAN_REPO:-babydragon/chuan}"
VERSION="${CHUAN_VERSION:-latest}"
BASE="${CHUAN_BASE_URL:-https://github.com}"
DRY_RUN=0
ENABLE=1
WITH_OPENTUNNEL=0
OPENTUNNEL_BIN_SRC=""
BOOTSTRAP_OAUTH=0
PROXY="${CHUAN_PROXY:-${https_proxy:-${http_proxy:-}}}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-enable) ENABLE=0; shift ;;
    --dry-run)   DRY_RUN=1; shift ;;
    --proxy)     [[ $# -ge 2 ]] || { echo "--proxy 需要参数" >&2; exit 2; }
                 PROXY="$2"; shift 2 ;;
    --proxy=*)   PROXY="${1#--proxy=}"; shift ;;
    --with-opentunnel) WITH_OPENTUNNEL=1; shift ;;
    --opentunnel-bin) [[ $# -ge 2 ]] || { echo "--opentunnel-bin 需要参数" >&2; exit 2; }
                      OPENTUNNEL_BIN_SRC="$2"; WITH_OPENTUNNEL=1; shift 2 ;;
    --opentunnel-bin=*) OPENTUNNEL_BIN_SRC="${1#--opentunnel-bin=}"; WITH_OPENTUNNEL=1; shift ;;
    --bootstrap-oauth-tunnel) BOOTSTRAP_OAUTH=1; WITH_OPENTUNNEL=1; shift ;;
    -h|--help)
      if [[ -r "$0" ]]; then sed -n '2,38p' "$0" | sed 's/^# \{0,1\}//'
      else echo "用法：install.sh [--no-enable] [--dry-run] [--proxy URL] [--with-opentunnel] [--opentunnel-bin P] [--bootstrap-oauth-tunnel]（CHUAN_VERSION=v0.1.0 指定版本）"
      fi
      exit 0 ;;
    *) echo "未知参数：$1" >&2; exit 2 ;;
  esac
done

die() { echo "错误：$*" >&2; exit 1; }
say() { echo "==> $*"; }
run() {
  if [[ $DRY_RUN -eq 1 ]]; then echo "  + $*"; else "$@"; fi
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" >/dev/null 2>&1 && pwd || echo .)"

# ---------- 找资产目录（release 解包 = 与本脚本同级；仓库 = deploy/） ----------
asset() {
  for d in "$SCRIPT_DIR" "$SCRIPT_DIR/deploy" "$SCRIPT_DIR/../adapters/oauth-mcp"; do
    [[ -f "$d/$1" ]] && { echo "$d/$1"; return 0; }
  done
  return 1
}

# ---------- 没有二进制就去下载 release ----------
if [[ -z "${BIN_SRC:-}" || ! -f "${BIN_SRC:-/nonexistent}" ]]; then
  if [[ -f "$SCRIPT_DIR/chuan" ]]; then
    BIN_SRC="$SCRIPT_DIR/chuan"
  elif [[ -f "$SCRIPT_DIR/../target/release/chuan" ]]; then
    BIN_SRC="$SCRIPT_DIR/../target/release/chuan"
  else
    [[ $EUID -eq 0 || $DRY_RUN -eq 1 ]] || die "需要 root"
    case "$(uname -m)" in
      riscv64)          ARCH=riscv64 ;;
      x86_64|amd64)     ARCH=x86_64 ;;
      aarch64|arm64)    ARCH=aarch64 ;;
      *) die "不支持的架构 $(uname -m)（可用 release 资产：riscv64 / x86_64）" ;;
    esac
    if [[ "$VERSION" == "latest" ]]; then
      REL="$BASE/$REPO/releases/latest/download"
      URL="$REL/chuan-$ARCH-linux-gnu.tar.gz"
    else
      REL="$BASE/$REPO/releases/download/$VERSION"
      URL="$REL/chuan-$VERSION-$ARCH-linux-gnu.tar.gz"
    fi
    command -v curl >/dev/null || die "需要 curl"
    command -v tar  >/dev/null || die "需要 tar"
    TMP="$(mktemp -d)"
    trap 'rm -rf "$TMP"' EXIT
    say "下载 $URL"
    FILE="$(basename "$URL")"
    CURL=(curl -fsSL --retry 3)
    [[ -n "$PROXY" ]] && CURL+=(-x "$PROXY")
    if ! "${CURL[@]}" -o "$TMP/$FILE" "$URL"; then
      if [[ "$VERSION" == "latest" ]]; then
        die "下载失败：latest 解析不到资产（可能还没有正式版，或该 release 未打包）。
     请显式指定版本重试：
       V=<tag>
       curl -fsSL \"$BASE/$REPO/releases/download/\$V/install.sh\" | sudo CHUAN_VERSION=\$V bash
     版本列表：$BASE/$REPO/releases"
      fi
      die "下载失败（版本不存在或网络不通；可用 --proxy 指定代理）"
    fi
    # 校验：release 里只有一个 SHA256SUMS，里面既有带版本号的包也有稳定别名
    if "${CURL[@]}" -o "$TMP/SHA256SUMS" "$REL/SHA256SUMS" 2>/dev/null \
       && grep -q " $FILE\$" "$TMP/SHA256SUMS"; then
      ( cd "$TMP" && grep " $FILE\$" SHA256SUMS | sha256sum -c - ) || die "校验失败，包可能损坏"
      say "校验通过（SHA256SUMS）"
    else
      echo "（取不到 SHA256SUMS，跳过校验）"
    fi
    mkdir -p "$TMP/pkg"
    tar -xzf "$TMP/$FILE" -C "$TMP/pkg"
    say "解开到 $TMP/pkg"
    ARGS=()
    [[ $DRY_RUN -eq 1 ]] && ARGS+=(--dry-run)
    [[ $ENABLE -eq 0 ]] && ARGS+=(--no-enable)
    # 可选组件开关必须原样透传：外层只负责下载，真正安装的是包内脚本。
    # 曾经漏掉这三项，`curl ... | bash -s -- --with-opentunnel` 会静默装成"没有 OpenTunnel"。
    [[ $WITH_OPENTUNNEL -eq 1 ]] && ARGS+=(--with-opentunnel)
    [[ -n "$OPENTUNNEL_BIN_SRC" ]] && ARGS+=(--opentunnel-bin "$OPENTUNNEL_BIN_SRC")
    [[ $BOOTSTRAP_OAUTH -eq 1 ]] && ARGS+=(--bootstrap-oauth-tunnel)
    # 内层脚本来自已发布的包，可能是旧版（不认识 --proxy），故只用环境变量透传；
    # 它本身只装本地文件、不联网。用 bash 而不是 exec，好让 trap 清掉临时目录。
    [[ -n "$PROXY" ]] && export CHUAN_PROXY="$PROXY"
    status=0
    bash "$TMP/pkg/install.sh" ${ARGS[@]+"${ARGS[@]}"} || status=$?
    # 必须在这里退出：否则会继续往下走「本地安装」分支，而下载路径没有 BIN_SRC，
    # set -u 会报 "BIN_SRC: 未绑定的变量"（rc.1/rc.2 的真实事故）。
    exit "$status"
  fi
fi

[[ -f "$BIN_SRC" ]] || die "找不到二进制 $BIN_SRC"
[[ $EUID -eq 0 || $DRY_RUN -eq 1 ]] || die "需要 root"

# ---------- 路径与身份 ----------
# CHUAN_ROOT：把安装根指到临时目录（打包/测试用，正常安装留空）
# CHUAN_USER / CHUAN_GROUP：服务用户（默认 chuan）
R="${CHUAN_ROOT:-}"
SVC_USER="${CHUAN_USER:-chuan}"
SVC_GROUP="${CHUAN_GROUP:-chuan}"
BIN="${R}/usr/local/bin/chuan"
ETC="${R}/etc/chuan"
SECRETS="$ETC/secrets"
STATE="${R}/var/lib/chuan"
UNITDIR="${R}/etc/systemd/system"

stat_mode()  { stat -c '%a' "$1" 2>/dev/null; }
stat_owner() { stat -c '%U:%G' "$1" 2>/dev/null; }
# stat 输出 `750`，配置里写的是 `0750`：必须按八进制数值比，否则每次都说"校正"。
same_mode()  { [[ $((8#$1)) -eq $((8#$2)) ]]; }

# 建目录；已存在就校正权限（幂等：可以反复执行，用来修历史安装）
ensure_dir() {
  local p=$1 mode=$2 owner=$3 group=$4 cur_m cur_o
  if [[ -d $p ]]; then
    cur_m=$(stat_mode "$p"); cur_o=$(stat_owner "$p")
    if ! same_mode "$cur_m" "$mode" || [[ $cur_o != "$owner:$group" ]]; then
      if [[ $DRY_RUN -eq 1 ]]; then
        echo "  ~ 校正 $p：$cur_m $cur_o → $mode $owner:$group"
      else
        chown "$owner:$group" "$p" && chmod "$mode" "$p"
        echo "  ~ 校正 $p：$cur_m $cur_o → $mode $owner:$group"
      fi
    fi
  else
    run install -d -m "$mode" -o "$owner" -g "$group" "$p"
  fi
}

ensure_file() {
  local p=$1 mode=$2 owner=$3 group=$4 cur_m cur_o
  [[ -f $p ]] || return 1
  cur_m=$(stat_mode "$p"); cur_o=$(stat_owner "$p")
  if ! same_mode "$cur_m" "$mode" || [[ $cur_o != "$owner:$group" ]]; then
    if [[ $DRY_RUN -eq 1 ]]; then
      echo "  ~ 校正 $p：$cur_m $cur_o → $mode $owner:$group"
    else
      chown "$owner:$group" "$p" && chmod "$mode" "$p"
      echo "  ~ 校正 $p：$cur_m $cur_o → $mode $owner:$group"
    fi
  fi
  return 0
}

# 1. 服务专用用户
if [[ -z $R ]]; then
  if ! id -u "$SVC_USER" >/dev/null 2>&1; then
    run useradd --system --home /var/lib/chuan --shell /usr/sbin/nologin "$SVC_USER"
    [[ $DRY_RUN -eq 1 ]] || say "已创建用户 $SVC_USER"
  fi
  if getent group lp >/dev/null 2>&1; then
    run usermod -aG lp "$SVC_USER"
  fi
fi

# 2. 二进制
say "安装 $BIN_SRC → $BIN"
run install -Dm755 -o root -g root "$BIN_SRC" "$BIN"

# 可选：安装 OpenTunnel CLI。它不是 chuan 的硬依赖；失败只警告，不阻断主安装。
install_opentunnel() {
  local dest="$R/usr/local/lib/chuan/opentunnel"
  local src="" tmp="" file=""
  if [[ -n "$OPENTUNNEL_BIN_SRC" ]]; then
    [[ -f "$OPENTUNNEL_BIN_SRC" ]] || { say "找不到 opentunnel：$OPENTUNNEL_BIN_SRC（跳过）"; return 0; }
    src="$OPENTUNNEL_BIN_SRC"
  else
    local arch
    case "$(uname -m)" in
      riscv64) arch=riscv64 ;;
      *) say "没有内置 OpenTunnel 资产（当前 $(uname -m)）；用 --opentunnel-bin 指定，跳过"; return 0 ;;
    esac
    local rel
    if [[ "$VERSION" == "latest" ]]; then
      rel="$BASE/$REPO/releases/latest/download"
      file="chuan-opentunnel-riscv64-linux-gnu.tar.gz"
    else
      rel="$BASE/$REPO/releases/download/$VERSION"
      file="chuan-opentunnel-riscv64-linux-gnu.tar.gz"
    fi
    command -v curl >/dev/null || { say "需要 curl 下载 OpenTunnel，跳过"; return 0; }
    command -v tar  >/dev/null || { say "需要 tar 解包 OpenTunnel，跳过"; return 0; }
    tmp="$(mktemp -d)"
    local curl_cmd=(curl -fsSL --retry 3)
    [[ -n "$PROXY" ]] && curl_cmd+=(-x "$PROXY")
    if ! "${curl_cmd[@]}" -o "$tmp/$file" "$rel/$file"; then
      say "下载 OpenTunnel 失败（可作为可选组件稍后手工安装）；跳过"
      # 从解开的 tar 安装时没有版本信息，默认会去找 latest——而 latest 可能还没有 OpenTunnel 资产。
      [[ "$VERSION" == "latest" ]] \
        && say "提示：从解开的 tar 安装时用 CHUAN_VERSION=<tag> 指定版本，否则会去 latest 找 OpenTunnel"
      rm -rf "$tmp"; return 0
    fi
    if "${curl_cmd[@]}" -o "$tmp/SHA256SUMS" "$rel/SHA256SUMS" 2>/dev/null        && grep -q " $file\$" "$tmp/SHA256SUMS"; then
      ( cd "$tmp" && grep " $file\$" SHA256SUMS | sha256sum -c - )         || { say "OpenTunnel 包校验失败；跳过"; rm -rf "$tmp"; return 0; }
    else
      say "取不到 OpenTunnel SHA256SUMS，拒绝安装未校验包；跳过"
      rm -rf "$tmp"
      return 0
    fi
    mkdir -p "$tmp/pkg"
    tar -xzf "$tmp/$file" -C "$tmp/pkg" || { say "OpenTunnel 包解压失败；跳过"; rm -rf "$tmp"; return 0; }
    src="$tmp/pkg/opentunnel"
    [[ -f "$src" ]] || { say "OpenTunnel 包里没有 opentunnel；跳过"; rm -rf "$tmp"; return 0; }
    run install -d -m 0755 -o root -g root "$dest"
    run install -Dm755 -o root -g root "$src" "$dest/opentunnel"
    [[ -f "$tmp/pkg/LICENSE-opentunnel" ]] && run install -Dm644 -o root -g root "$tmp/pkg/LICENSE-opentunnel" "$dest/LICENSE-opentunnel"
    [[ -f "$tmp/pkg/VERSION" ]] && run install -Dm644 -o root -g root "$tmp/pkg/VERSION" "$dest/VERSION"
    rm -rf "$tmp"
    say "OpenTunnel 已安装：$dest/opentunnel"
    return 0
  fi
  run install -d -m 0755 -o root -g root "$dest"
  run install -Dm755 -o root -g root "$src" "$dest/opentunnel"
  say "OpenTunnel 已安装：$dest/opentunnel"
}

# 3. 目录（新装建、旧装校正）
# /etc/chuan 必须与 unit 的 ConfigurationDirectoryMode 一致（0750），组为服务组：
# 否则 daemon 读不到 0640 的配置，systemd 每次启动还会告警。
ensure_dir "$ETC"            0750 root "$SVC_GROUP"
# secrets 目录要让服务用户"进得去"（x 位）；ssh/ 存加密私钥；文件权限见第 5 步
ensure_dir "$SECRETS"        0750 root "$SVC_GROUP"
ensure_dir "$SECRETS/ssh"    0750 root "$SVC_GROUP"
# agent 通过 publish_playbook 写这里（D23/D35），必须让服务用户可写
ensure_dir "$ETC/playbooks"  0770 root "$SVC_GROUP"
ensure_dir "$ETC/prompts"    0750 root "$SVC_GROUP"
# 运行期新增的服务写这里；必须让服务用户可写，否则重启就丢
ensure_dir "$ETC/services.d" 0770 root "$SVC_GROUP"
# 命令条目（D31）：内核在主人批准后写，agent 无写路径。与 services.d 同权限。
ensure_dir "$ETC/commands.d"  0770 root "$SVC_GROUP"
# ipptool 的窄查询定义（耗材/墨量）：只读数据，不需要可写
ensure_dir "$ETC/ipptool"     0755 root root
# 角色目录：agent 的 role 工具会往里写，必须让服务用户可写（与 services.d 同理）
ensure_dir "$ETC/roles"      0770 root "$SVC_GROUP"
# 权限申请草稿（capability 工具只写这里，不改配置）
ensure_dir "$ETC/capabilities" 0770 root "$SVC_GROUP"
ensure_dir "$STATE"          0750 "$SVC_USER" "$SVC_GROUP"
ensure_dir "$STATE/backups"  0750 "$SVC_USER" "$SVC_GROUP"
# daemon 运行期自建的目录：存在就顺手校正
# timers：宿主 lane 里 agent 放监控脚本的地方（[host.path] 默认已授权）
ensure_dir "$STATE/timers" 0750 "$SVC_USER" "$SVC_GROUP"
for d in workspaces inbox skills media files rt; do
  [[ -d "$STATE/$d" ]] && ensure_dir "$STATE/$d" 0750 "$SVC_USER" "$SVC_GROUP"
done

if [[ $WITH_OPENTUNNEL -eq 1 ]]; then
  install_opentunnel
fi
ensure_dir "$STATE/oauth" 0750 "$SVC_USER" "$SVC_GROUP"
# provider manifest 是配置（和 services.d 同类），不放状态目录
ensure_dir "$ETC/oauth" 0750 root "$SVC_GROUP"
# providers.d 要给服务用户写权限：清单由 agent 起草、主人批准后由核心进程落盘
# （与 services.d 同理；沙盒与宿主 lane 都看不到 /etc，写入口只有工具）。
ensure_dir "$ETC/oauth/providers.d" 0770 root "$SVC_GROUP"

# OAuth helper 的服务定义（安装期数据；D48：不写 chuan.toml）。
# 只补缺不覆盖：token_file 与 tools 是 helper 的契约，改了会连不上。
if [[ $WITH_OPENTUNNEL -eq 1 ]]; then
  oauth_svc="$ETC/services.d/oauth.toml"
  if [[ -f "$oauth_svc" ]]; then
    say "$oauth_svc 已存在，保持不变"
  elif [[ $DRY_RUN -eq 1 ]]; then
    echo "  + 写 $oauth_svc（本地 OAuth helper 服务定义）"
  else
    cat > "$oauth_svc" <<'OAUTH_SVC'
# 本地 OAuth helper：auth_begin / auth_status / auth_refresh。
# 由安装脚本生成；helper 写出的 token 在 <state>/oauth/<provider>/ 下。
kind = "mcp"
base = "http://127.0.0.1:8790/mcp"
token_file = "/var/lib/chuan/oauth/mcp-token"
tools = ["auth_begin", "auth_status", "auth_refresh"]
OAUTH_SVC
    chown root:"$SVC_GROUP" "$oauth_svc"
    chmod 0640 "$oauth_svc"
    say "已生成 $oauth_svc（helper 的本地 MCP 服务定义）"
  fi
fi

# 3b. 默认命令条目（只补缺，不覆盖）
if [[ $DRY_RUN -eq 1 ]]; then
  say "[dry-run] 会补齐 $ETC/commands.d/ 的默认条目"
else
  for f in printer_list printer_status supplies print_file; do
    src="$(asset "commands/$f.toml" || true)"
    [[ -n $src ]] || continue
    if [[ -f "$ETC/commands.d/$f.toml" ]]; then
      say "$ETC/commands.d/$f.toml 已存在，保持不变"
    else
      run install -Dm0640 -o root -g "$SVC_GROUP" "$src" "$ETC/commands.d/$f.toml" || true
    fi
  done
  # ipptool 的窄查询定义（supplies 指向它）
  src="$(asset "ipptool/supplies.test" || true)"
  if [[ -n $src ]]; then
    if [[ -f "$ETC/ipptool/supplies.test" ]]; then
      say "$ETC/ipptool/supplies.test 已存在，保持不变"
    else
      run install -Dm0644 -o root -g root "$src" "$ETC/ipptool/supplies.test" || true
    fi
  fi
  # supplies 需要打印机名（IPP 没有"默认打印机"的 URI）：首次安装按本机队列填一次枚举。
  # 只改占位 ["default"]，不覆盖已经填过的文件。
  if [[ -f "$ETC/commands.d/supplies.toml" ]] && command -v lpstat >/dev/null 2>&1; then
    printers="$(lpstat -e 2>/dev/null | sed 's/.*/"&"/' | paste -sd, - || true)"
    if [[ -n ${printers:-} ]]; then
      sed -i "s|printer = { enum = \[\"default\"\] }|printer = { enum = [$printers] }|" \
        "$ETC/commands.d/supplies.toml" || true
      say "supplies 的打印机枚举：$printers"
    fi
  fi
fi

# 4. 配置（不覆盖已有）
CFG="$(asset chuan.toml.example)" || die "缺少 chuan.toml.example"
if [[ -f "$ETC/chuan.toml" ]]; then
  say "$ETC/chuan.toml 已存在，保持不变（只校正权限）"
  ensure_file "$ETC/chuan.toml" 0640 root "$SVC_GROUP"
else
  run install -Dm640 -o root -g "$SVC_GROUP" "$CFG" "$ETC/chuan.toml"
  [[ $DRY_RUN -eq 1 ]] || say "已生成 $ETC/chuan.toml（按需修改 allowed_users / model / 路径）"
fi

# 5. 凭据文件权限校正
#    - unit 里 LoadCredential / LoadCredentialEncrypted 引用的（以及 chuan_master* / *.cred / *.bak*）：
#      systemd 以 root 读或仅主密钥/备份 → 0400 root:root
#    - 其余（service 的 token_file、ssh/ 下私钥密文）：daemon 以服务用户读 → 0440 root:<group>
declare -A ROOT_ONLY=()
UNIT_SRC="$(asset chuan.service || true)"
if [[ -n $UNIT_SRC ]]; then
  while IFS= read -r line; do
    case $line in
      LoadCredential=*)
        spec=${line#LoadCredential=}
        ROOT_ONLY[${spec%%:*}]=1
        ROOT_ONLY[$(basename "${spec#*:}")]=1
        ;;
      LoadCredentialEncrypted=*)
        spec=${line#LoadCredentialEncrypted=}
        ROOT_ONLY[${spec%%:*}]=1
        ROOT_ONLY[$(basename "${spec#*:}")]=1
        ;;
    esac
  done < "$UNIT_SRC"
fi
if [[ -d $SECRETS ]]; then
  while IFS= read -r f; do
    [[ -f $f ]] || continue
    base=$(basename "$f")
    if [[ -n "${ROOT_ONLY[$base]:-}" || $base == chuan_master || $base == chuan_master.* || $base == *.cred || $base == *.bak || $base == *.bak.* ]]; then
      ensure_file "$f" 0400 root root
    else
      ensure_file "$f" 0440 root "$SVC_GROUP"
    fi
  done < <(find "$SECRETS" -maxdepth 1 -type f 2>/dev/null)
  if [[ -d $SECRETS/ssh ]]; then
    ensure_dir "$SECRETS/ssh" 0750 root "$SVC_GROUP"
    while IFS= read -r f; do
      [[ -f $f ]] || continue
      base=$(basename "$f")
      if [[ $base == *.bak || $base == *.bak.* ]]; then
        ensure_file "$f" 0400 root root
      else
        ensure_file "$f" 0440 root "$SVC_GROUP"
      fi
    done < <(find "$SECRETS/ssh" -maxdepth 1 -type f 2>/dev/null)
  fi
fi

# 6. systemd 单元
for u in chuan.service chuan-backup.service chuan-backup.timer; do
  f="$(asset "$u")" || die "缺少 $u"
  if [[ -z $R ]]; then
    run install -Dm644 -o root -g root "$f" "/etc/systemd/system/$u"
  else
    run install -Dm644 -o root -g root "$f" "$UNITDIR/$u"
  fi
done
# hostd：提到 root 的单元要按服务账号的 uid/gid 生成（unit 里没有"别的用户"的 uid 占位符）
HOSTD="$(asset chuan-hostd.service)" || true
if [[ -z $HOSTD ]]; then
  # 静默跳过过一次：rc.20 的发布包漏了这个文件，装完 chuan-hostd 一直是 inactive，
  # 表现是 pkg 报"连接失败"，查半天才发现 unit 根本不存在。
  say "警告：包里没有 chuan-hostd.service —— 提权通道（pkg/apt）不会安装。\n     这是打包清单遗漏，请反馈；需要的话可先用 --root 安装补上"
else
  UID_SVC="$(id -u "$SVC_USER" 2>/dev/null || echo 1000)"
  GID_SVC="$(id -g "$SVC_GROUP" 2>/dev/null || id -g "$SVC_USER" 2>/dev/null || echo 1000)"
  # 用 mktemp 而不是往 $ETC 里写：dry-run 时 $ETC 可能真的指向 /etc/chuan，
  # 那里没有目录就会失败（第一次就踩了），而且 dry-run 不该碰系统目录。
  tmp_unit="$(mktemp)"
  sed -e "s/@CHUAN_UID@/$UID_SVC/g" -e "s/@CHUAN_GID@/$GID_SVC/g" "$HOSTD" > "$tmp_unit"
  if [[ -z $R ]]; then
    run install -Dm644 "$tmp_unit" /etc/systemd/system/chuan-hostd.service
  else
    run install -Dm644 "$tmp_unit" "$UNITDIR/chuan-hostd.service"
  fi
  rm -f "$tmp_unit"
fi

# OAuth helper（可选，跟 --with-opentunnel 一起装；或者已装过时升级同步更新 unit）。
OAUTH_UNIT="$(asset chuan-oauth-mcp.service)" || true
if [[ -z $R ]]; then
  OAUTH_UNIT_DST="/etc/systemd/system/chuan-oauth-mcp.service"
else
  OAUTH_UNIT_DST="$UNITDIR/chuan-oauth-mcp.service"
fi
OAUTH_INSTALLED=0
if [[ $WITH_OPENTUNNEL -eq 1 || -f "$OAUTH_UNIT_DST" ]]; then
  if [[ -n $OAUTH_UNIT ]]; then
    run install -Dm644 -o root -g root "$OAUTH_UNIT" "$OAUTH_UNIT_DST"
    OAUTH_INSTALLED=1
  elif [[ $WITH_OPENTUNNEL -eq 1 ]]; then
    say "包里没有 chuan-oauth-mcp.service；跳过 OAuth helper（可稍后按文档手工放）"
  fi
fi

if [[ -z $R ]]; then
  run systemctl daemon-reload
  # 宿主执行（D22 L1）：`systemctl --user` 需要 user manager；journalctl 需要 journal 组。
  # 两者都只在真实系统上做，--root 安装（打包/交叉）时跳过。
  # 上一次安装留下的失败计数（例如 unit 写错导致 226/NAMESPACE）会挡住本次启动
  run systemctl reset-failed chuan.service || true
  if [[ -n $HOSTD && $ENABLE -eq 1 ]]; then
    run systemctl reset-failed chuan-hostd.service || true
    run systemctl enable chuan-hostd.service
    # 必须 restart 而不是 --now：unit 已在跑时 `--now` 不会重启，
    # 结果就是"二进制换了、root 那个进程还跑着旧代码"（rc.22→rc.23 踩过）。
    if systemctl is-active --quiet chuan-hostd.service; then
      run systemctl restart chuan-hostd.service
    else
      run systemctl start chuan-hostd.service
    fi
    # 防御：历史上 hostd 的 unit 写过 StateDirectory=chuan，systemd 会把 /var/lib/chuan
    # chown 成 root，导致 chuan 绑不上 /ws。每次装完再校正一次属主。
    run chown "$SVC_USER:$SVC_GROUP" "$STATE"
    run chmod 0750 "$STATE"
  fi
  if command -v loginctl >/dev/null 2>&1; then
    run loginctl enable-linger "$SVC_USER"
  else
    say "没有 loginctl：跳过 enable-linger（宿主 lane 的 user systemd 将不可用）"
  fi
fi

if [[ $BOOTSTRAP_OAUTH -eq 1 ]]; then
  if [[ -z $R && $DRY_RUN -eq 0 ]]; then
    boot_script="$(asset bootstrap-oauth-tunnel.sh || true)"
    if [[ -n "$boot_script" && -x "${R}/usr/local/lib/chuan/opentunnel/opentunnel" ]]; then
      say "创建 OAuth 回调 tunnel（可选，可能需要 1–2 分钟）"
      CHUAN_USER="$SVC_USER" CHUAN_GROUP="$SVC_GROUP" \
      OPENTUNNEL_BIN="${R}/usr/local/lib/chuan/opentunnel/opentunnel" \
      CHUAN_OAUTH_DIR="$STATE/oauth/opentunnel" \
      bash "$boot_script" || say "OpenTunnel bootstrap 未完成（不影响 chuan；可稍后重跑该脚本）"
    else
      say "没有 opentunnel 或 bootstrap 脚本；跳过 OAuth tunnel 创建"
    fi
  else
    say "[dry-run/临时根] 跳过 OAuth tunnel bootstrap"
  fi
fi

cat <<NEXT
下一步（未自动执行）：
  1) 放密钥（systemd 以 root 读，服务用户看不到）：
       install -m 0400 -o root -g root <token>   /etc/chuan/secrets/telegram_token
       install -m 0400 -o root -g root <api-key> /etc/chuan/secrets/zai_key
     其它服务凭据（service 的 token_file）用 0440 root:$SVC_GROUP，否则 daemon 读不到：
       install -m 0440 -o root -g $SVC_GROUP <token> /etc/chuan/secrets/<name>
  2) 编辑 /etc/chuan/chuan.toml（allowed_users、model、路径）
  3) 启用：
       systemctl enable --now chuan.service
       systemctl enable --now chuan-backup.timer
  4) 看日志： journalctl -u chuan -f

目录与权限（本脚本会建好并校正已有安装）：
  /etc/chuan                0750 root:$SVC_GROUP
  /etc/chuan/secrets        0750 root:$SVC_GROUP   （文件见上）
  /etc/chuan/secrets/ssh    0750 root:$SVC_GROUP   （SSH 加密私钥，0440 root:$SVC_GROUP）
  /etc/chuan/services.d     0770 root:$SVC_GROUP   （运行期加的服务写这里）
  /etc/chuan/commands.d     0770 root:$SVC_GROUP   （命令条目，D31：写进表即免审批）
  /etc/chuan/ipptool        0755 root:root         （ipptool 查询定义，如墨量）
  /etc/chuan/roles          0770 root:$SVC_GROUP   （子 agent 角色，agent 可写、热加载）
  /etc/chuan/capabilities   0770 root:$SVC_GROUP   （权限申请草稿，agent 只写这里）
  /etc/chuan/playbooks      0770 root:$SVC_GROUP   （agent 沉淀的规范，可写、热加载）
  /etc/chuan/oauth          0750 root:$SVC_GROUP   （OAuth helper；providers.d/ 0770，agent 走审批写）
  /var/lib/chuan            0750 $SVC_USER:$SVC_GROUP
  /var/lib/chuan/timers     0750 $SVC_USER:$SVC_GROUP  （宿主 lane 的监控脚本；[host.path] 已授权）

宿主执行（D22）：
  - chuan-hostd.service 是**提权通道**（root）：只在 [[host_elevated.grant]] 里列出的
    argv 前缀能跑（默认是空的 = 一律拒绝），执行前会存 dpkg 快照，并写
    /var/lib/chuan/host-access.jsonl。不需要就 systemctl disable --now chuan-hostd
  - 已 enable-linger $SVC_USER：systemctl --user 才能用（user timer 跑在独立 slice，
    不吃 chuan.service 的 MemoryMax）
  - unit 里已加 SupplementaryGroups=systemd-journal（journalctl 要读系统日志）
  - unit 已一次性放开通用可写位置（/mnt /media /srv /run/media）：加可写目录只改
    chuan.toml 的 [host.path]，不用再动 unit；其它位置才需要 ReadWritePaths
  - 授权表就在本配置文件（改完热加载，不用重启）；默认表见 chuan.toml 的 [host] 段

OAuth（可选）：
  - --with-opentunnel 会额外装 chuan-oauth-mcp.service 与 OpenTunnel，并创建回调 tunnel；
  - provider manifest 放 /etc/chuan/oauth/providers.d/（配置，不是状态）；
  - chuan 侧的服务定义放 /etc/chuan/services.d/<name>.toml，**不用改 chuan.toml**。

代理说明：
  - 下载/安装阶段：--proxy 或 CHUAN_PROXY / https_proxy
  - 运行阶段：写在 /etc/chuan/chuan.toml 的 [proxy] url（Telegram、web_fetch、
    沙盒脚本、装包都用它，不需要在 systemd 里再加 Environment）
NEXT

if [[ -z $R ]]; then
  # helper 要先于 chuan 起来（chuan 启动时拉 MCP 工具目录）。
  if [[ $ENABLE -eq 1 && $WITH_OPENTUNNEL -eq 1 && -n $OAUTH_UNIT ]]; then
    run systemctl reset-failed chuan-oauth-mcp.service || true
    run systemctl enable chuan-oauth-mcp.service
    if systemctl is-active --quiet chuan-oauth-mcp.service; then
      run systemctl restart chuan-oauth-mcp.service
    else
      run systemctl start chuan-oauth-mcp.service
    fi
  elif [[ $ENABLE -eq 1 && $OAUTH_INSTALLED -eq 1 ]]; then
    # 已有 install 过 chuan-oauth-mcp.service 且正在跑：升级未带 --with-opentunnel 也要重启它以切换新二进制
    if systemctl is-active --quiet chuan-oauth-mcp.service 2>/dev/null; then
      run systemctl reset-failed chuan-oauth-mcp.service || true
      run systemctl restart chuan-oauth-mcp.service
    fi
  fi
  if [[ $ENABLE -eq 1 ]]; then
    run systemctl enable --now chuan.service
    run systemctl enable --now chuan-backup.timer
    say "已启用 chuan.service 与 chuan-backup.timer"
  fi
  # enable --now 对已在运行的服务不会重启：升级后必须显式 restart 才会用上新二进制
  if systemctl is-active --quiet chuan.service 2>/dev/null; then
    say "chuan.service 正在运行（可能是旧进程）：升级后请执行 systemctl restart chuan"
  fi
fi
