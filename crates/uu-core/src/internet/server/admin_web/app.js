'use strict';

const $ = (name) => document.getElementById(name);
const message = {
  account_credentials_invalid: '账号、密码不正确，或者账号已停用。',
  administrator_required: '只有服务器管理员可以操作。',
  account_already_exists: '此邮箱已存在。',
  account_password_length: '密码须为 12–1024 个 UTF-8 字节。',
  device_ownership_changed: '设备已不在原账号的已撤销列表中，请刷新。',
  device_transfer_target_unavailable: '目标账号未启用或不允许入网。',
  device_transfer_zone_unavailable: '目标区域已变更，请刷新。',
  invalid_admin_origin: '请使用从地址栏打开的本机 SSH 隧道地址。',
  account_server_busy: '服务正忙，请稍后重试。',
  rate_limited: '请求过多，请稍后再试。',
};
let credentials = null;
let view = null;
let owner = '';
let pending = false;
let transfer = null;

function notice(value, failure = false) {
  $('notice').textContent = value;
  $('notice').classList.toggle('error', failure);
}

function node(tag, value, className) {
  const item = document.createElement(tag);
  if (value !== undefined) item.textContent = value;
  if (className) item.className = className;
  return item;
}

function button(label, handler, className) {
  const result = node('button', label, className);
  result.type = 'button';
  result.addEventListener('click', handler);
  return result;
}

function options(select, items) {
  select.replaceChildren(...items.map(([key, title]) => new Option(title, key)));
}

async function manage(action, success = '', preferredOwner) {
  if (!credentials || pending) return false;
  pending = true;
  notice('正在与服务器通信…');
  try {
    const response = await fetch('/api/manage', {
      method: 'POST', headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({type: 'manage', ...credentials, action}),
      cache: 'no-store', credentials: 'omit', redirect: 'error',
    });
    const reply = await response.json();
    if (!response.ok || reply.type !== 'managed') {
      if (response.status === 401 || reply.code === 'administrator_required') signOut();
      throw new Error(message[reply.code] ?? `服务器拒绝请求（${reply.code || response.status}）。`);
    }
    view = reply.view;
    owner = preferredOwner ?? owner;
    render();
    notice(success);
    return true;
  } catch (error) {
    notice(error.message || '无法连接账号服务端。', true);
    return false;
  } finally {
    pending = false;
  }
}

function signOut() {
  credentials = null;
  view = null;
  owner = '';
  if ($('transfer').open) $('transfer').close();
  $('login').reset();
  render();
}

function eligible(device) {
  return view.accounts.filter((a) => a.email !== device.email && a.enabled && a.permissions.enroll);
}

function render() {
  $('signin').hidden = !!view;
  $('dashboard').hidden = !view;
  if (!view) return;
  $('operator').textContent = view.email;
  if (!view.accounts.some((a) => a.email === owner)) owner = view.email;
  options($('owner'), view.accounts.map((a) => [a.email, a.email]));
  $('owner').value = owner;
  const selected = view.accounts.find((a) => a.email === owner);
  const zones = view.zones.filter((z) => z.email === owner);
  $('summary').textContent = `${selected.role === 'admin' ? '管理员' : '普通账号'} · ${selected.enabled ? '已启用' : '已停用'} · ${zones.length} 个区域`;
  const permissions = ['enroll', 'connect', 'host'];
  const labels = ['允许入网', '允许连接', '允许发布'];
  const info = node('div', undefined, 'row');
  info.append(node('span', permissions.map((p, i) => selected.permissions[p] ? labels[i] : `不${labels[i]}`).join(' · ')));
  if (selected.email !== view.email) {
    const actions = node('div', undefined, 'actions');
    actions.append(button(selected.enabled ? '停用此账号' : '启用此账号', () => {
      if (!selected.enabled || confirm(`停用 ${selected.email} 并撤销其当前访问？`)) {
        void manage({op: 'set_account', ...selected, enabled: !selected.enabled}, '账号状态已更新。');
      }
    }));
    info.append(actions);
  }
  $('accounts').replaceChildren(info);

  const rows = view.devices.filter((d) => d.email === owner ||
    (owner === view.email && d.revoked && !view.accounts.some((a) => a.email === d.email)));
  $('devices').replaceChildren(...rows.map(renderDevice));
  if (!rows.length) $('devices').append(node('p', '当前网络没有登记或待领取的设备。', 'muted'));
}

function renderDevice(device) {
  const row = node('article', undefined, 'row');
  const title = node('div', undefined, 'row-head');
  title.append(node('strong', device.name || '保留的设备身份'), node('span',
    device.revoked ? '已撤销' : device.pending ? '待领取' : '已登记',
    'status ' + (device.revoked ? 'revoked' : device.pending ? 'pending' : '')));
  const actions = node('div', undefined, 'actions');
  if (device.revoked) {
    actions.append(button('解除归属', () => {
      if (confirm(`解除 ${device.email} 下这个设备 ID 的归属？旧凭据仍然无效。`)) {
        void manage({op: 'release_device', device: device.device, source_email: device.email}, '已解除设备归属。');
      }
    }, 'danger'));
    const move = button('转移到指定账号', () => openTransfer(device));
    move.disabled = !eligible(device).length;
    actions.append(move);
  } else {
    actions.append(button(device.pending ? '取消入网授权' : '撤销设备', () => {
      if (confirm(`撤销 ${device.name || device.device} 的服务器准入？`)) {
        void manage({op: 'revoke_device', device: device.device}, '设备授权已撤销。');
      }
    }, 'danger'));
  }
  row.append(title, node('span', [device.email, device.zone].filter(Boolean).join(' · '), 'muted'),
    node('code', device.device), actions);
  return row;
}

function transferZones() {
  const inputs = $('transfer-form').elements;
  const zones = view.zones.filter((z) => z.email === inputs.target.value).map((z) => [z.zone, z.zone]);
  options(inputs.zone, [['', '选择区域'], ...zones]);
}

function openTransfer(device) {
  transfer = device;
  $('transfer-device').textContent = `${device.email} · ${device.device}`;
  const form = $('transfer-form');
  form.reset();
  options(form.elements.target, [['', '选择账号'], ...eligible(device).map((a) => [a.email, a.email])]);
  transferZones();
  $('transfer').showModal();
}

$('login').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (pending) return;
  const fields = event.currentTarget.elements;
  credentials = {email: fields.email.value.trim(), password: fields.password.value};
  fields.password.value = '';
  if (!await manage({op: 'list'}, '已连接账号管理服务。')) credentials = null;
});
$('owner').addEventListener('change', (event) => { owner = event.target.value; render(); });
$('logout').addEventListener('click', () => { if (!pending) { signOut(); notice('已退出。'); } });
$('refresh').addEventListener('click', () => void manage({op: 'list'}, '已刷新。'));
$('create').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (pending) return;
  const form = event.currentTarget;
  const email = form.elements.email.value.trim();
  const password = form.elements.password.value;
  form.elements.password.value = '';
  if (await manage({op: 'create_account', email, password, role: 'member',
    permissions: {enroll: true, connect: true, host: true}}, '普通账号已创建。', email.toLowerCase())) form.reset();
});
$('transfer-form').elements.target.addEventListener('change', transferZones);
$('cancel-transfer').addEventListener('click', () => $('transfer').close());
$('transfer').addEventListener('close', () => { transfer = null; });
$('transfer-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (!transfer || pending) return;
  const fields = event.currentTarget.elements;
  const target = fields.target.value;
  const action = {op: 'transfer_device', device: transfer.device, source_email: transfer.email,
    target_email: target, zone: fields.zone.value, name: fields.name.value.trim()};
  $('transfer').close();
  await manage(action, '已提交转移。请在原设备使用「已获设备授权」领取。', target);
});

void fetch('/api/version', {cache: 'no-store', credentials: 'omit'}).then((r) => r.json()).then((build) => {
  $('version').textContent = build.revision ? `v${build.version} · ${build.revision.slice(0, 12)}` : `v${build.version}`;
}).catch(() => { $('version').textContent = '无法读取服务端版本'; });
