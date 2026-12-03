"""tunlink.py <ns_a> <addr_a> <ns_b> <addr_b> <delay_ms> <loss_file>: netem in user space, for
a kernel without it. Joins two network namespaces by a TUN device in each and forwards every IP
packet between them, delayed by delay_ms and lost with the probability in percent that
loss_file holds, independently in each direction. Prints "up" once both ends are configured;
re-reads loss_file on SIGHUP. Runs as root until killed."""
import fcntl, heapq, os, random, select, signal, struct, subprocess, sys, time

TUNSETIFF, IFF_TUN, IFF_NO_PI = 0x400454CA, 0x0001, 0x1000
na, aa, nb, ab, delay, loss_file = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], float(sys.argv[5]) / 1000, sys.argv[6]


def tun(name):
    fd = os.open('/dev/net/tun', os.O_RDWR)
    fcntl.ioctl(fd, TUNSETIFF, struct.pack('16sH', name.encode(), IFF_TUN | IFF_NO_PI))
    os.set_blocking(fd, False)
    return fd


def read_loss(*_):
    global loss
    loss = float(open(loss_file).read()) / 100


read_loss()
signal.signal(signal.SIGHUP, read_loss)
fa, fb = tun('tla'), tun('tlb')
for dev, ns, me, peer in (('tla', na, aa, ab), ('tlb', nb, ab, aa)):
    for cmd in (['link', 'set', dev, 'netns', ns], ['-n', ns, 'addr', 'add', me, 'peer', peer, 'dev', dev],
                ['-n', ns, 'link', 'set', dev, 'up'], ['-n', ns, 'link', 'set', 'lo', 'up']):
        subprocess.run(['ip', *cmd], check=True)
print('up', flush=True)

other, queue, seq, rng = {fa: fb, fb: fa}, [], 0, random.Random()
while True:
    wait = max(0.0, queue[0][0] - time.monotonic()) if queue else 1.0
    try:
        ready, _, _ = select.select([fa, fb], [], [], wait)
    except InterruptedError:
        continue
    now = time.monotonic()
    for fd in ready:
        while True:
            try:
                p = os.read(fd, 65536)
            except BlockingIOError:
                break
            if rng.random() >= loss:
                heapq.heappush(queue, (now + delay, seq, other[fd], p))
                seq += 1
    while queue and queue[0][0] <= time.monotonic():
        _, _, fd, p = heapq.heappop(queue)
        try:
            os.write(fd, p)
        except OSError:
            pass
