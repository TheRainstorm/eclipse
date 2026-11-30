#!/usr/bin/env python3
"""Native viewer checks in an owned headless Sway; never inject into the user's desktop."""
import yaml
import argparse
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gui', type=Path, required=True)
    parser.add_argument('--cli', type=Path, required=True)
    parser.add_argument('--input-driver', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--renderer', choices=('gles2', 'pixman'), default='gles2')
    parser.add_argument('--decoder', choices=('sw', 'auto', 'hw'), default='auto')
    parser.add_argument('--multi-dpi', action='store_true')
    parser.add_argument('--expect-hardware', action='store_true')
    parser.add_argument('--soak-seconds', type=int, default=0,
                        help='Keep generated viewing active for 0..3600 seconds before closing')
    args = parser.parse_args()
    if not 0 <= args.soak_seconds <= 3600:
        parser.error('--soak-seconds must be 0..3600')
    os.umask(0o077)
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    runtime = Path(tempfile.mkdtemp(prefix='uu-native-wayland-'))
    env = os.environ.copy()
    for name in ('DISPLAY', 'WAYLAND_DISPLAY', 'SWAYSOCK', 'DBUS_SESSION_BUS_ADDRESS', 'UU_AUTOCONNECT', 'UU_FORCE_JOIN'):
        env.pop(name, None)
    env.update(ECLIPSE_PROFILE_DIR=str(out / "profile"), XDG_RUNTIME_DIR=str(runtime), XDG_DATA_HOME=str(out / 'data'),
               XDG_STATE_HOME=str(out / 'state'), UU_SIGNING_KEY_FILE=str(out / 'absent-signing-key'),
               WLR_BACKENDS='headless', WLR_HEADLESS_OUTPUTS='2' if args.multi_dpi else '1',
               WLR_LIBINPUT_NO_DEVICES='1', WLR_RENDERER=args.renderer,
               WLR_RENDER_DRM_DEVICE='/dev/dri/renderD128',
               UU_DECODER='hw' if args.expect_hardware else args.decoder, RUST_LOG='error')
    data = out / 'profile' / 'data'
    data.mkdir(parents=True)
    (data / 'gui-settings.yaml').write_text(yaml.safe_dump(dict(
        hud=True, clipboard=False, muted=True, lan_discovery=False,
        onboarding_dismissed=True, close_to_tray=False, app_autostart=False)))
    marker = out / 'compositor-shortcut'
    config = out / 'sway.conf'
    config.write_text(f'bindsym Mod4+c exec touch {marker}\n'
                      'output HEADLESS-1 mode 1600x1000@60Hz position 0 0 scale 1\n'
                      'output HEADLESS-2 mode 1280x800@60Hz position 1600 0 scale 1.5\n'
                      'xwayland disable\nseat seat0 fallback true\ndefault_border none\n'
                      'focus_follows_mouse no\nfor_window [app_id=".*"] floating enable\n')
    logs = []
    sway = host = gui = keyboard = None
    window_id = None

    def log(name):
        file = (out / name).open('w')
        logs.append(file)
        return file

    def wait(check, seconds=15, *, description=None):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if gui and gui.poll() is not None:
                raise RuntimeError('Native GUI ended unexpectedly')
            value = check()
            if value:
                return value
            time.sleep(.1)
        failure = dict(condition=description or check.__name__,
                       gui_exit=gui.poll() if gui else None,
                       host_exit=host.poll() if host else None,
                       compositor_exit=sway.poll() if sway else None)
        (out / 'wait-failure.json').write_text(json.dumps(failure, indent=2))
        raise TimeoutError('Owned native Wayland condition timed out: ' + json.dumps(failure))

    def ipc(command, kind=None):
        command = ['swaymsg', '-r'] + (['-t', kind] if kind else [command])
        value = json.loads(subprocess.check_output(command, env=env, text=True, timeout=3))
        if isinstance(value, list) and any(not item.get('success', True) for item in value):
            raise RuntimeError('Owned compositor command failed')
        return value

    def nodes(node):
        yield node
        for child in node.get('nodes', []) + node.get('floating_nodes', []):
            yield from nodes(child)

    def window():
        nonlocal window_id
        owned = [node for node in nodes(ipc('', 'get_tree')) if node.get('pid') == gui.pid]
        mapped = [node for node in owned if node.get('visible')]
        if len(mapped) > 1:
            raise RuntimeError('A hidden workspace coordinator became a visible extra window')
        if window_id is None:
            # A stream workspace also owns a hidden coordinating root. Pin the
            # mapped stream surface, then retain its compositor identity across
            # fullscreen and output changes, even while visibility transitions.
            chosen = next((node for node in mapped if node.get('focused')), None)
            if chosen is None and len(mapped) == 1:
                chosen = mapped[0]
            if chosen is not None:
                window_id = chosen['id']
        return next((node for node in owned if node['id'] == window_id), None)

    def window_command(command):
        ipc(f'[con_id="{window_id}"] {command}')

    def keys(key, mods=('ctrl', 'alt')):
        keyboard.stdin.write(json.dumps(dict(mods=list(mods), key=key)) + '\n')
        keyboard.stdin.flush()
        if not select.select([keyboard.stdout], [], [], 8)[0] or json.loads(keyboard.stdout.readline()) != {'ok': True}:
            raise RuntimeError('Owned virtual keyboard failed')

    def events():
        result = []
        for path in (out / 'profile' / 'state' / 'diagnostics').glob('uu-session-*.jsonl'):
            for line in path.read_text().splitlines():
                try:
                    result.append(json.loads(line))
                except ValueError:
                    pass
        return sorted(result, key=lambda event: event.get('at_ms', 0))

    def screenshot(name, output='HEADLESS-1'):
        subprocess.run(['grim', '-o', output, str(out / (name + '.png'))], env=env, check=True)

    def latest_geometry():
        return next((event for event in reversed(events())
                     if event.get('event') == 'window_geometry'), {})

    def hold_geometry(expected):
        # Outlive the application's two-second initial-fit retry budget. A late
        # size/position replay must fail even if the first configure was right.
        deadline = time.monotonic() + 2.2
        while time.monotonic() < deadline:
            if gui.poll() is not None or host.poll() is not None:
                raise RuntimeError('Owned viewing ended during its geometry check')
            actual = window()['rect']
            if any(abs(actual[key] - expected[key]) > 2 for key in expected):
                raise RuntimeError(f'Application replaced compositor geometry: {expected} -> {actual}')
            time.sleep(.1)

    def move_output(name):
        before = window()['rect'].copy()
        window_command('move container to output ' + name)
        outputs = ipc('', 'get_outputs')
        output = next(output for output in outputs if output['name'] == name)
        (out / ('dpi-' + name + '.json')).write_text(json.dumps(outputs, indent=2))
        wait(lambda: abs(latest_geometry().get('pixels_per_point', 0) - output['scale']) < .01,
             description='viewer scale after moving to ' + name)
        moved = window()['rect'].copy()
        if any(abs(moved[key] - before[key]) > 2 for key in ('width', 'height')):
            raise RuntimeError('Moving an owned window must preserve its compositor size')
        hold_geometry(moved)
        # Wayland placement and resizing belong to the compositor. Give this
        # owned window an explicit fitting size, then verify the client accepts
        # it rather than demanding the retired automatic 80% migration policy.
        area = output['rect']
        width, height = int(area['width'] * .8), int(area['height'] * .8)
        window_command(f'resize set width {width} px height {height} px')
        def configured_size():
            actual = window()['rect']
            geometry = latest_geometry()
            bounds = geometry.get('logical_screen_rect', [0, 0, 0, 0])
            return (abs(actual['width'] - width) <= 2
                    and abs(actual['height'] - height) <= 2
                    and abs(bounds[2] - bounds[0] - width) <= 2
                    and abs(bounds[3] - bounds[1] - height) <= 2
                    and abs(geometry.get('pixels_per_point', 0) - output['scale']) < .01)
        wait(configured_size, description='viewer accepts compositor size on ' + name)
        window_command('move position center')
        configured = window()['rect'].copy()
        hold_geometry(configured)
        return configured, latest_geometry()['pixels_per_point']

    try:
        sway = subprocess.Popen(['sway', '-c', str(config), '--unsupported-gpu'], env=env, stdout=log('sway.log'), stderr=subprocess.STDOUT)
        def compositor():
            sockets = list(runtime.glob('sway-ipc.*.sock'))
            displays = [path for path in runtime.glob('wayland-*') if not path.name.endswith('.lock')]
            if sockets and displays:
                env.update(SWAYSOCK=str(sockets[0]), WAYLAND_DISPLAY=displays[0].name)
                return True
            if sway.poll() is not None:
                raise RuntimeError('Owned compositor failed to start')
        wait(compositor, 10)
        ipc('focus output HEADLESS-1')
        keyboard = subprocess.Popen([str(args.input_driver.resolve())], env=env, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=log('keyboard.log'), text=True)
        if not select.select([keyboard.stdout], [], [], 10)[0] or json.loads(keyboard.stdout.readline()) != {'ready': True}:
            raise RuntimeError('Owned virtual input driver did not become ready')
        invitation = out / 'session.eclipse-invite.json'
        host = subprocess.Popen([str(args.cli.resolve()), 'native-host', '--synthetic', '--invitation-file', str(invitation), '--max-seconds', str(90 + args.soak_seconds)], env=env, stdout=log('host.log'), stderr=subprocess.STDOUT)
        wait(invitation.exists)
        gui = subprocess.Popen([str(args.gui.resolve()), '--native-invitation', str(invitation)], env=env, stdout=log('gui.log'), stderr=subprocess.STDOUT)
        wait(window, description='mapped stream surface')
        wait(lambda: any(event.get('event') == 'first_frame' for event in events()), description='first decoded stream frame')
        wait(lambda: window().get('focused'), description='focused stream surface')
        screenshot('window')
        keys('s'); keys('s')
        if not yaml.safe_load((data / 'gui-settings.yaml').read_text()).get('muted'):
            raise RuntimeError('A native viewing shortcut overwrote the saved audio preference')
        keys('x')
        wait(lambda: window().get('fullscreen_mode') == 1, description='enter fullscreen')
        screenshot('fullscreen')
        keys('c', ('logo',))
        wait(marker.exists, description='readonly viewer leaves compositor shortcut local')
        keys('x')
        wait(lambda: window().get('fullscreen_mode') == 0, description='exit fullscreen')
        result = dict(native_viewer=True, fullscreen=True, local_system_shortcut_in_readonly=True)
        if args.multi_dpi:
            try:
                result['cross_dpi_rect'], result['cross_dpi_scale'] = move_output('HEADLESS-2')
            except (TimeoutError, RuntimeError):
                (out / 'dpi-failed-window.json').write_text(json.dumps(window(), indent=2))
                screenshot('dpi-failed', 'HEADLESS-2')
                raise
            screenshot('cross-dpi', 'HEADLESS-2')
            # Moving a container to another output does not focus that output.
            # Keep the final shortcut inside this test's own focused window.
            window_command('focus')
            wait(lambda: window().get('focused'))
            keys('x')
            wait(lambda: window().get('fullscreen_mode') == 1)
            keys('x')
            wait(lambda: window().get('fullscreen_mode') == 0)
            result['cross_dpi_return_rect'], result['cross_dpi_return_scale'] = move_output('HEADLESS-1')
            result['compositor_geometry_preserved'] = True
            window_command('move position center, focus')
            wait(lambda: window().get('focused'))
        sample = wait(lambda: next((event for event in reversed(events()) if event.get('event') == 'video_stats' and event.get('decoded', 0) >= 120), None))
        if sample['errors'] or sample['input_sent']:
            raise RuntimeError('Native readonly viewing had decode errors or forwarded input')
        if args.expect_hardware and not sample['backend'].lower().startswith('vaapi ('):
            raise RuntimeError('Native viewer did not remain on VAAPI')
        deadline = time.monotonic() + args.soak_seconds
        last_progress = time.monotonic()
        initial_decoded = sample['decoded']
        while time.monotonic() < deadline:
            if gui.poll() is not None or host.poll() is not None:
                raise RuntimeError('Owned generated viewing ended during its soak')
            if window() is None:  # Also reject a coordinator mapped later.
                raise RuntimeError('Owned stream surface disappeared during its soak')
            latest = next((event for event in reversed(events())
                           if event.get('event') == 'video_stats'), sample)
            if latest.get('errors') or latest.get('input_sent'):
                raise RuntimeError('Owned viewing failed or forwarded readonly input during its soak')
            if args.expect_hardware and not latest['backend'].lower().startswith('vaapi ('):
                raise RuntimeError('Owned viewing left VAAPI during its soak')
            if latest['decoded'] > sample['decoded']:
                sample = latest
                last_progress = time.monotonic()
            if time.monotonic() - last_progress > 12:
                raise RuntimeError('Owned generated viewing stopped progressing during its soak')
            time.sleep(.2)
        result['soak_seconds'] = args.soak_seconds
        result['soak_decoded'] = sample['decoded'] - initial_decoded
        result['stats'] = sample
        keys('q')
        gui.wait(timeout=6)
        host.wait(timeout=6)
        if gui.returncode or host.returncode:
            raise RuntimeError('Native viewing did not close cleanly')
        # Visibility is requested for the ordinary root window. Ensure that
        # suppressing presentation of a hidden coordinator keeps the home UI.
        window_id = None
        gui = subprocess.Popen([str(args.gui.resolve())], env=env,
                               stdout=log('home.log'), stderr=subprocess.STDOUT)
        wait(window, description='mapped home surface after stream exit')
        wait(lambda: window().get('focused'), description='focused home surface')
        screenshot('home')
        window_command('kill')
        gui.wait(timeout=8)
        if gui.returncode:
            raise RuntimeError('Owned home window did not close cleanly')
        result['home_root_visible'] = True
        result['clean_exit'] = True
        (out / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
        print(json.dumps(result))
    except Exception:
        # Retain the failing compositor's diagnostics in CI without emitting
        # invitation contents, account state, or the host's authenticated data.
        if sway and sway.poll() is None and env.get('SWAYSOCK'):
            try:
                tree = ipc('', 'get_tree')
                owned = [node for node in nodes(tree) if gui and node.get('pid') == gui.pid]
                print('Owned Wayland windows: ' + json.dumps(owned), file=sys.stderr)
                (out / 'failed-windows.json').write_text(json.dumps(owned, indent=2))
            except (OSError, ValueError, subprocess.SubprocessError):
                pass
        for name in ('sway.log', 'keyboard.log', 'gui.log', 'home.log'):
            path = out / name
            if path.exists():
                print(f'Owned Wayland test {name}:\n{path.read_text(errors="replace")[-6000:]}', file=sys.stderr)
        raise
    finally:
        for process in (gui, host, keyboard, sway):
            if process and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill(); process.wait(timeout=5)
        (out / 'session.eclipse-invite.json').unlink(missing_ok=True)
        shutil.rmtree(runtime)
        for file in logs:
            file.close()


if __name__ == '__main__':
    main()
