#!/usr/bin/env python3
"""Upgrades a self-hosted install under two offline players, who must stay connected.

Takes two builds of the CLI, whose versions' images the engine holds as `localhost/chunk-*`; `just upgrade-smoke` makes
both. It installs the old one, deploys examples/local, and upgrades to the new one while a player keeps calling the
backend, whose longest wait it reports, and others keep joining. Then one player moves between sessions and the other is moved with `--now`: both
must be transferred to the new gateway, into the session they belong in. It removes everything it created, and refuses to
run beside another install.
"""
import argparse
import asyncio
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent / 'smoke'))
import bot  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
API = 'http://localhost:8080'
PORT = 25575
OVERRIDE = """\
services:
  gateway-a: &offline
    environment:
      CHUNK_OFFLINE_LOGINS: "1"
      RUST_LOG: info,chunk_proxy=debug
  gateway-b: *offline
"""
WORKLOADS = ('cell', 'runner', 'jvm')


def step(message):
    print(f'[{time.strftime("%H:%M:%S")}] {message}', flush=True)


class Install:
    def __init__(self, engine, old, new, directory):
        self.engine, self.old, self.new, self.directory = engine, old, new, directory
        self.recorders = {}
        self.env = os.environ | {'CHUNK_API_URL': API, 'CHUNK_PROJECT': 'smoke'}

    def run(self, *argv, check=True, timeout=900):
        result = subprocess.run(list(map(str, argv)), env=self.env, timeout=timeout, capture_output=True, text=True)
        if check and result.returncode != 0:
            raise RuntimeError(f'{argv[0]} {argv[1]} failed:\n{result.stdout}{result.stderr}')
        return result.stdout.strip()

    def server(self, chunk, command, *arguments):
        print(self.run(chunk, 'server', command, '--directory', self.directory, *arguments), flush=True)

    def containers(self, *filters, state='running'):
        """The matching containers, as {name: image}."""
        arguments = [argument for item in filters for argument in ('--filter', item)]
        status = ['--filter', f'status={state}'] if state else ['-a']
        lines = self.run(self.engine, 'ps', *status, *arguments, '--format', '{{.Names}} {{.Image}}').splitlines()
        return dict(line.split() for line in lines)

    def workload(self, name, **options):
        return self.containers(f'label=chunk.workload={name}', **options)

    def gateways(self):
        found = self.containers('label=com.docker.compose.project=chunk')
        return {name: image for name, image in found.items() if 'gateway' in name}

    def record(self):
        """Follows the containers' events and the old cell's logs, which are gone with it, into files for `logs`."""
        [cell] = self.workload('cell')
        commands = {
            'events': ('events', '--filter', 'type=container', '--format',
                       '{{.TimeNano}} {{.Action}} {{.Actor.Attributes.name}}' if self.engine == 'docker' else '{{.}}'),
            'old cell': ('logs', '--follow', '--timestamps', '--since', '0s', cell),
        }
        for name, command in commands.items():
            path = self.directory / f'{name}.log'
            with path.open('w') as output:
                self.recorders[path] = subprocess.Popen([self.engine, *command], stdout=output,
                                                        stderr=subprocess.STDOUT)

    def deploy(self):
        settings = (self.directory / '.env').read_text()
        self.env['CHUNK_TOKEN'] = re.search(r'^CHUNK_OPERATOR_TOKEN=(.+)$', settings, re.MULTILINE)[1]
        self.run(self.old, 'projects', 'create', 'smoke')
        self.run(self.old, 'environments', 'create', 'staging')
        self.run(self.old, 'deploy', ROOT / 'examples/local', '--env', 'staging', timeout=1800)
        return re.search(r'env-[0-9a-f]{24}\.localhost', self.run(self.old, 'environments'))[0]

    def recorded(self):
        for path, recorder in self.recorders.items():
            recorder.terminate()
            recorder.wait()
            lines = [line for line in path.read_text().splitlines() if 'exec_' not in line]
            print(f'--- {path.stem}', *lines, sep='\n', flush=True)

    def logs(self):
        for name in self.containers('network=chunk', state=None) | self.gateways():
            print(f'--- {name}', flush=True)
            subprocess.run([self.engine, 'logs', '--timestamps', '--tail', '200', name], check=False,
                           stderr=subprocess.STDOUT)

    def remove(self):
        if 'CHUNK_TOKEN' in self.env:
            self.run(self.new, 'environments', 'delete', 'staging', '--wait', '--yes', check=False)
        compose = ['compose', '--project-directory', self.directory, '--profile', 'gateway-a', '--profile', 'gateway-b']
        self.run(self.engine, *compose, 'stop', check=False)
        for workload in WORKLOADS:
            for name in self.workload(workload, state=None):
                self.run(self.engine, 'rm', '-f', '-v', name, check=False)
        for volume in self.run(self.engine, 'volume', 'ls', '-q', '--filter', 'label=chunk.workload=cell').split():
            self.run(self.engine, 'volume', 'rm', volume, check=False)
        self.run(self.engine, *compose, 'down', '-v', check=False)


async def join(player, transferred=False):
    await player.connect(transferred)
    await player.wait(lambda: player.plays > 0 and player.teleports > 0, 'play and spawn', 180)


async def follow(player):
    """Waits for the transfer a gateway sends `player`, then logs in again the way a client does."""
    await player.wait(lambda: player.transferred, 'transferred', 60)
    again = bot.Bot(player.name, player.address, player.protocol)
    await join(again, transferred=True)
    return again


async def play(install, hostname, version):
    protocol = json.loads((bot.DATA / 'protocol.json').read_text())
    stays, moves, late = (bot.Bot(name, (hostname, PORT), protocol) for name in ('Stays', 'Moves', 'Late'))
    players = [stays, moves]
    try:
        await join(stays)
        await join(moves)
        waits, done = [], asyncio.Event()

        async def collect():
            """Has `stays` change its saved coins, through the backend, without a pause."""
            coins = 0
            while not done.is_set():
                coins += 1
                started = time.monotonic()
                await stays.command('coin', f'Coins: {coins} |', 120)
                waits.append(time.monotonic() - started)
                await asyncio.sleep(0.05)
            return coins

        async def keep_joining():
            """Has a new player join, and leave again, until the upgrade is over."""
            count = 0
            while not done.is_set():
                visitor = bot.Bot(f'Visitor{count}', (hostname, PORT), protocol)
                try:
                    await join(visitor)
                finally:
                    await visitor.close()
                count += 1
                await asyncio.sleep(0.2)
            return count

        collecting = asyncio.create_task(collect())
        await asyncio.sleep(3)
        usual = sorted(waits)[len(waits) // 2]
        jvms = set(install.workload('jvm'))
        joining = asyncio.create_task(keep_joining())
        install.record()
        step('upgrading')
        await asyncio.to_thread(install.server, install.new, 'upgrade')

        def replaced():
            images = [*install.workload('cell').values(), *install.workload('runner').values()]
            return len(images) >= 2 and all(image.endswith(f':{version}') for image in images)

        deadline = time.monotonic() + 300
        while not await asyncio.to_thread(replaced):
            for task in (collecting, joining):
                if task.done():
                    await task
            if time.monotonic() > deadline:
                raise TimeoutError('the cell and the function runner still run the old version')
            await asyncio.sleep(1)
        await asyncio.sleep(10)
        done.set()
        coins, visitors = await asyncio.gather(collecting, joining)
        step(f'PASS: {coins} backend calls answered throughout; usually in {usual:.3f}s, the longest in {max(waits):.2f}s')
        if not jvms <= set(install.workload('jvm')):
            raise RuntimeError('the upgrade replaced the JVMs')
        if len(install.gateways()) != 2:
            raise RuntimeError(f'expected both gateways to run, found {install.gateways()}')
        for player in (stays, moves):
            if player.error or player.transferred:
                raise RuntimeError(f'{player.name} did not stay on its connection')
        step('PASS: both players kept their connections and JVMs')

        step(f'PASS: {visitors} players joined during the upgrade')

        players.append(late)
        await join(late)
        step('PASS: a new player joined')
        moves.send('chat_command', bot.string('travel arena'))
        arrived = await follow(moves)
        players.append(arrived)
        await arrived.message('Welcome to Arena')
        step('PASS: a player who changed servers arrived there through the new gateway')

        leaving = asyncio.create_task(asyncio.to_thread(install.server, install.new, 'upgrade', '--now'))
        returned = await follow(stays)
        players.append(returned)
        await returned.message(f'Coins: {coins} |')
        await leaving
        if len(install.gateways()) != 1:
            raise RuntimeError(f'expected one gateway to run, found {install.gateways()}')
        step('PASS: --now moved the last player and stopped the old gateway')
        for player in (late, arrived, returned):
            if player.error:
                raise player.error
    finally:
        for player in players:
            await player.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('old', type=Path, help='the CLI to install with')
    parser.add_argument('new', type=Path, help='the CLI to upgrade with, of a later version')
    args = parser.parse_args()
    engine = 'podman' if shutil.which('podman') else 'docker'
    if subprocess.run([engine, 'network', 'inspect', 'chunk'], capture_output=True).returncode == 0:
        sys.exit('a `chunk` network already exists, so another install may be running')
    with tempfile.TemporaryDirectory(prefix='chunk-upgrade-smoke-') as directory:
        install = Install(engine, args.old.resolve(), args.new.resolve(), Path(directory))
        (install.directory / 'compose.override.yaml').write_text(OVERRIDE)
        version = install.run(install.new, '--version').removeprefix('chunk ')
        try:
            step('installing')
            install.server(install.old, 'install', '--image-registry', 'localhost', '--player-port', PORT)
            step('deploying examples/local')
            hostname = install.deploy()
            asyncio.run(play(install, hostname, version))
        except BaseException:
            install.logs()
            raise
        finally:
            install.recorded()
            step('removing the install')
            install.remove()


if __name__ == '__main__':
    main()
