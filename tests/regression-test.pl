#!/usr/bin/perl
#
# Regression test suite for proxmox-offline-mirror.
#
# Requires: setup-test-repo.pl in the same directory, a built binary.
# Requires: faketime, python3 (http.server), sq, xz, timeout (coreutils)
#
# Usage: regression-test.pl [path-to-binary]

use v5.36;

use Cwd qw(abs_path);
use Digest::SHA ();
use File::Basename qw(dirname);
use File::Path qw(make_path);
use POSIX ();
use Time::HiRes ();
use File::Temp qw(tempdir);
use JSON ();
use Test::More;

use PVE::Tools qw(run_command);

my $script_dir = dirname(abs_path($0));
my $pom_bin = $ARGV[0] // "$script_dir/../target/debug/proxmox-offline-mirror";

die "ERROR: binary not found at $pom_bin - build first with 'cargo build'\n"
    unless -x $pom_bin;

for my $cmd (qw(faketime python3 sq timeout xz)) {
    system("command -v $cmd >/dev/null 2>&1") == 0
        or die "ERROR: $cmd not found\n";
}

my $testdir = tempdir('pom-regtest.XXXXXX', TMPDIR => 1, CLEANUP => 1);

# snapshot names have 1-second granularity (epoch-based), use faketime to
# give each snapshot create call a distinct timestamp without sleeping
my $time_offset = 0;

sub advance_time { $time_offset += 100 }

# The command line for one invocation of the binary. faketime runs its command as a child, so a
# timeout on the faketime process would leave a hanging binary behind, still holding its locks:
# `timeout` bounds the binary itself instead. Everything is local, a hanging invocation is a bug,
# and the bound makes it fail the suite instead of stalling CI.
sub pom_cmd($args) {
    return "faketime -f '+${time_offset}s' timeout -k 5 110 $pom_bin $args";
}

sub pom($args, %opts) {
    my $out = '';
    my $rc;
    eval {
        $rc = run_command(
            pom_cmd($args),
            outfunc => sub($line) { $out .= "$line\n" },
            errfunc => sub($line) { $out .= "$line\n" },
            noerr => $opts{noerr},
            timeout => 120,
        );
    };
    if (my $err = $@) {
        return (1, $out) if $opts{noerr};
        # the error names the command and its exit status, the output says why it failed
        die $out eq '' ? $err : "${err}output of the failed command:\n$out";
    }
    return ($opts{noerr} ? ($rc, $out) : (0, $out));
}

sub pom_ok($args) {
    my (undef, $out) = pom($args);
    return $out;
}

# Run a command with --output-format json and return the decoded stdout. Unlike pom(), stderr is
# not merged in, as diagnostics would corrupt the JSON document. Pass noerr => 1 for commands
# that report a problem through their exit status but still have to emit a usable document.
sub pom_json($args, %opts) {
    my $out = '';
    run_command(
        pom_cmd("$args --output-format json"),
        outfunc => sub($line) { $out .= "$line\n" },
        errfunc => sub($line) { note("stderr: $line") },
        noerr => $opts{noerr},
        timeout => 120,
    );
    return JSON::decode_json($out);
}

# Assert a command fails. Optionally pin WHY: a bare exit-code check also passes when the
# binary crashes, times out, or fails for a completely unrelated reason, which matters most for
# the assertions guarding signature verification.
sub pom_fails($args, $desc, $expect = undef) {
    my ($rc, $out) = pom($args, noerr => 1);
    cmp_ok($rc, '>', 0, $desc);
    like($out, $expect, "$desc - for the expected reason") if $expect;
    return $out;
}

sub add_package($name, $version) {
    run_command(
        [
            'perl',
            "$script_dir/setup-test-repo.pl",
            "$testdir/fixture",
            '--add-package',
            $name,
            $version,
        ],
        quiet => 1,
    );
}

sub add_rpm_package($name, $version) {
    run_command(
        [
            'perl',
            "$script_dir/setup-test-rpm-repo.pl",
            "$testdir/fixture",
            '--add-package',
            $name,
            $version,
        ],
        quiet => 1,
    );
}

my $http_pid;

sub stop_http_server () {
    return if !$http_pid;
    kill('TERM', $http_pid);
    waitpid($http_pid, 0);
    $http_pid = undef;
}

END {
    # local, so that the waitpid in stopping the server cannot change the exit status: a run that
    # died before its first test has to fail, and otherwise Test::More's own END block, which runs
    # after this one, sets the status to the number of failed tests
    local $?;
    stop_http_server();
}

# exit through the END block above on a signal as well, so the server and the tempdir go too
$SIG{INT} = $SIG{TERM} = sub { exit 1 };

run_command(['perl', "$script_dir/setup-test-repo.pl", "$testdir/fixture"], quiet => 1);
run_command(['perl', "$script_dir/setup-test-rpm-repo.pl", "$testdir/fixture"], quiet => 1);

my $http_log = "$testdir/http-server.log";

$http_pid = fork();
die "fork: $!\n" unless defined $http_pid;
if ($http_pid == 0) {
    chdir "$testdir/fixture/repo" or die;
    open(STDOUT, '>', $http_log) or die;
    open(STDERR, '>&', \*STDOUT) or die;
    # port 0 makes the kernel assign a free port, so parallel runs of this suite (or anything
    # else on the host) cannot race for a fixed range; the actual port is parsed from the
    # server's startup line below, which it only prints once bound and listening
    exec('python3', '-u', '-m', 'http.server', '0', '--bind', '127.0.0.1');
    die "exec: $!\n";
}

# Parse the assigned port from the server's startup message (up to 5 seconds).
my $port;
for my $try (1 .. 50) {
    if (open(my $fh, '<', $http_log)) {
        while (my $line = <$fh>) {
            if ($line =~ /^Serving HTTP on 127\.0\.0\.1 port (\d+)/) {
                $port = $1;
                last;
            }
        }
        close($fh);
    }
    last if defined($port);
    if ($try == 50) {
        my $log = eval { PVE::Tools::file_get_contents($http_log) } // '(no log)';
        die "HTTP server failed to start within 5 seconds, log:\n$log\n";
    }
    select(undef, undef, undef, 0.1);
}

my $config = "$testdir/pom.cfg";
my $base = "$testdir/mirror-data";
my $key = "$testdir/fixture/keys/test-key.pub";
my $repo = "deb http://127.0.0.1:$port testing main";
my $rpm_repo = "http://127.0.0.1:$port/rpm";
my $mirror_dir = "$base/test-mirror";

$ENV{PROXMOX_OFFLINE_MIRROR_CONFIG} = $config;

# Shared state across subtests (sequential pipeline).
my ($out, $snap1, $snap2, $snap3, $snap_count);

# A repository whose Release.gpg is a FIFO: the test server blocks opening it until this side
# opens it too, so a snapshot creation of it stalls in its first request for as long as needed.
sub add_stalling_mirror($id, @options) {
    my $dists = "$testdir/fixture/repo/dists/$id";
    make_path($dists);
    POSIX::mkfifo("$dists/Release.gpg", 0644) or die "mkfifo: $!\n";
    pom_ok("config mirror add"
        . " --id $id"
        . " --repository 'deb http://127.0.0.1:$port $id main'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$testdir/$id'"
        . " --verify false"
        . " --sync false"
        . join('', map { " $_" } @options));
}

# Let a stalled request go on: it reads an empty file. A writer coming and going before the
# server opened the FIFO would go unnoticed and leave the request stalled, so wait for the
# reader: until there is one, opening for writing without blocking fails.
sub release_stalling_mirror($id) {
    my $fifo = "$testdir/fixture/repo/dists/$id/Release.gpg";
    for (1 .. 1000) {
        if (sysopen(my $fh, $fifo, POSIX::O_WRONLY | POSIX::O_NONBLOCK)) {
            close($fh);
            return;
        }
        die "open $fifo: $!\n" if $! != POSIX::ENXIO;
        Time::HiRes::sleep(0.01);
    }
    die "no request waits on $fifo\n";
}

sub remove_stalling_mirror($id) {
    unlink("$testdir/fixture/repo/dists/$id/Release.gpg") or die "unlink: $!\n";
    rmdir("$testdir/fixture/repo/dists/$id") or die "rmdir: $!\n";
    pom_ok("config mirror remove --id $id --remove-data true");
}

subtest "config management" => sub {
    pom_ok("config mirror add"
        . " --id test-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --architectures all"
        . " --base-dir '$base'"
        . " --verify-mode size"
        . " --sync false");
    ok(-f $config, "config file created");

    $out = pom_ok("config mirror list");
    like($out, qr/test-mirror/, "mirror listed");

    # --config is a global option: accepted before the subcommand and, pointing at an empty
    # config here, overriding the environment variable
    $out = pom_ok("--config '$testdir/nonexistent.cfg' config mirror list");
    unlike($out, qr/test-mirror/, "global --config before subcommand overrides env var");

    $out = pom_ok("config mirror show --id test-mirror");
    like($out, qr/testing main/, "mirror show has repository");
};

subtest "legacy verify-bool config compat" => sub {
    # Configs written by the released binary used `verify = true|false`. The option is now named
    # `verify-mode`, with `verify` kept as a deprecated property alias and `VerifyMode::from_str`
    # mapping the old bool spellings (true -> full, false -> none). Old lines must still load,
    # with the key canonicalized to `verify-mode` and the value to a mode name.
    my $legacy_cfg = "$testdir/legacy.cfg";
    my %spellings = (
        true => 'full',
        yes => 'full',
        1 => 'full',
        false => 'none',
        no => 'none',
        0 => 'none',
    );
    open(my $fh, '>', $legacy_cfg) or die "open: $!\n";
    for my $spelling (sort keys %spellings) {
        print {$fh} "mirror: legacy-$spelling\n"
            . "\tarchitectures amd64\n"
            . "\tbase-dir $base\n"
            . "\tkey-path $key\n"
            . "\trepository $repo\n"
            . "\tsync false\n"
            . "\tverify $spelling\n\n";
    }
    close($fh);

    local $ENV{PROXMOX_OFFLINE_MIRROR_CONFIG} = $legacy_cfg;
    $out = pom_ok("config mirror list");
    like($out, qr/legacy-true/, "legacy 'verify' config loaded via alias");
    for my $spelling (sort keys %spellings) {
        $out = pom_ok("config mirror show --id legacy-$spelling --output-format json-pretty");
        like(
            $out,
            qr/"verify-mode": "$spellings{$spelling}"/,
            "verify $spelling maps to $spellings{$spelling}",
        );
        unlike($out, qr/"verify":/, "old verify key not emitted");
    }

    # Writing the configuration back, as any update does, stores the mode names for every entry,
    # not only the updated one: the old spellings would otherwise live on under the new key.
    pom_ok("config mirror update --id legacy-true --sync true");
    my $written = PVE::Tools::file_get_contents($legacy_cfg);
    unlike($written, qr/^\tverify /m, "the old key is not written back");
    unlike(
        $written,
        qr/^\tverify-mode (?!full$|none$)/m,
        "nor is an old spelling under the new key",
    );
};

subtest "signature verification rejects wrong key" => sub {
    # Point a mirror at the same repo but configure an unrelated key that did NOT sign it; the
    # Release/InRelease signature check must fail, so snapshot creation must fail. This guards the
    # core security property, which the other subtests cannot, as they all use the right key.
    my $wrong_key = "$testdir/fixture/keys/test-wrong-key.pub";
    pom_ok("config mirror add"
        . " --id wrong-key-mirror"
        . " --repository '$repo'"
        . " --key-path '$wrong_key'"
        . " --architectures amd64"
        . " --base-dir '$base'"
        . " --verify true"
        . " --sync false");
    # the old option name is an alias that takes the old boolean spellings, with a value
    $out = pom_ok("config mirror show --id wrong-key-mirror --output-format json-pretty");
    like($out, qr/"verify-mode": "full"/, "--verify true on the command line maps to full");
    pom_fails(
        "mirror snapshot create wrong-key-mirror",
        "snapshot create fails when the repo is signed by a different key",
        qr/No valid signature found/,
    );
    pom_ok("config mirror remove --id wrong-key-mirror --remove-data true");

    # A keyring holding the signing key next to others, like the distribution keyrings, has to
    # verify without listing the keys that did not sign, which reads like a failure.
    # Concatenated rather than merged, which sorts by fingerprint: the unrelated key has to come
    # first, so that one that cannot verify the signature is looked at before the right one.
    my $ring = "$testdir/fixture/keys/test-keyring.pgp";
    my $certs = '';
    for my $cert ($wrong_key, $key) {
        run_command(['sq', 'packet', 'dearmor', '--output', "$ring.part", $cert], quiet => 1);
        $certs .= PVE::Tools::file_get_contents("$ring.part");
        unlink("$ring.part") or die "unlink: $!\n";
    }
    PVE::Tools::file_set_contents($ring, $certs);
    pom_ok("config mirror add"
        . " --id keyring-mirror"
        . " --repository '$repo'"
        . " --key-path '$ring'"
        . " --architectures amd64"
        . " --base-dir '$base'"
        . " --verify false"
        . " --sync false");
    $out = pom_ok("mirror snapshot create keyring-mirror --dry-run");
    like($out, qr/^Success$/m, "a keyring with the signing key verifies");
    unlike($out, qr/Missing key|errors:/, "without reporting the keys that did not sign");
    pom_ok("config mirror remove --id keyring-mirror --remove-data true");
};

subtest "RPM-MD repositories" => sub {
    my $rpm_key = "$testdir/fixture/keys/test-key.pub";
    my $rpm_base = "$testdir/rpm-mirror-data";
    my $rpm_dir = "$rpm_base/rpm-test";

    pom_fails(
        "config mirror add"
            . " --id rpm-missing-key"
            . " --repository-type rpm-md"
            . " --repository '$rpm_repo'"
            . " --architectures x86_64"
            . " --base-dir '$rpm_base'"
            . " --verify-mode full"
            . " --sync false",
        "signed RPM-MD mirrors require a key or explicit unsigned opt-in",
        qr/require 'key-path'/,
    );

    pom_ok("config mirror add"
        . " --id rpm-test"
        . " --repository-type rpm-md"
        . " --repository '$rpm_repo'"
        . " --key-path '$rpm_key'"
        . " --architectures x86_64"
        . " --base-dir '$rpm_base'"
        . " --verify-mode full"
        . " --sync false");

    my $medium_dir = "$testdir/rpm-medium";
    mkdir($medium_dir) or die "mkdir $medium_dir: $!\n";
    my $apt_only = qr/Offline media support APT mirrors only.*rpm-test/;
    pom_fails(
        "config media add --id rpm-medium --mirrors test-mirror --mirrors rpm-test"
            . " --mountpoint '$medium_dir' --sync false --verify-mode size",
        "a medium cannot be created with an RPM mirror",
        $apt_only,
    );
    pom_ok("config media add --id rpm-medium --mirrors test-mirror"
        . " --mountpoint '$medium_dir' --sync false --verify-mode size");
    pom_fails(
        "config media update --id rpm-medium --mirrors test-mirror --mirrors rpm-test",
        "a medium cannot be updated with an RPM mirror",
        $apt_only,
    );
    unlike(pom_ok("config media show --id rpm-medium"), qr/rpm-test/, "failed update is not saved");

    pom_ok("config mirror add --id medium-transition --repository '$repo' --key-path '$key'"
        . " --architectures amd64 --base-dir '$rpm_base' --sync false --verify-mode size");
    pom_ok("config media update --id rpm-medium --mirrors test-mirror --mirrors medium-transition");
    pom_ok("config mirror update --id medium-transition --repository-type rpm-md"
        . " --repository '$rpm_repo'");
    pom_fails(
        "medium sync rpm-medium",
        "sync rejects a mirror changed to RPM after medium configuration",
        qr/Offline media support APT mirrors only.*medium-transition/,
    );
    ok(!-e "$medium_dir/.mirror-state", "rejected sync does not write medium state");
    ok(!-e "$medium_dir/test-mirror", "rejected sync does not copy earlier APT mirrors");
    pom_ok("config media update --id rpm-medium --mirrors test-mirror");
    pom_ok("config media remove --id rpm-medium --remove-data true");
    pom_ok("config mirror remove --id medium-transition --remove-data true");

    $out = pom_ok("mirror snapshot create rpm-test --max-downloads 4");
    like($out, qr/Verified repomd\.xml signature/, "signed repomd metadata verified");
    like($out, qr/Downloading 2 RPM package\(s\)/, "selected x86_64 and noarch payloads");
    my ($rpm_snap1) = pom_ok("mirror snapshot list rpm-test") =~ /^- (\S+)/m;
    like($rpm_snap1 // '', qr/T/, "RPM-MD snapshot created");
    ok(-f "$rpm_dir/$rpm_snap1/repodata/repomd.xml", "repomd.xml is snapshotted");
    ok(-f "$rpm_dir/$rpm_snap1/repodata/repomd.xml.asc", "signature is snapshotted");
    ok(-f "$rpm_dir/$rpm_snap1/Packages/demo-1.0-1.x86_64.rpm", "selected RPM is snapshotted");
    ok(-f "$rpm_dir/$rpm_snap1/Packages/common-1.0-1.noarch.rpm", "noarch RPM is snapshotted");
    ok(
        !-e "$rpm_dir/$rpm_snap1/Packages/foreign-1.0-1.aarch64.rpm",
        "unconfigured architecture is excluded",
    );

    # Stall the second download so the first must already be linked before the run finishes.
    my $interrupt_base = "$testdir/rpm-interrupt-data";
    my $interrupt_dir = "$interrupt_base/rpm-interrupt";
    my $blocked = "$testdir/fixture/repo/rpm/Packages/demo-1.0-1.x86_64.rpm";
    rename($blocked, "$blocked.saved") or die "rename: $!\n";
    POSIX::mkfifo($blocked, 0644) or die "mkfifo: $!\n";
    pom_ok("config mirror add"
        . " --id rpm-interrupt"
        . " --repository-type rpm-md"
        . " --repository '$rpm_repo'"
        . " --key-path '$rpm_key'"
        . " --architectures x86_64"
        . " --base-dir '$interrupt_base'"
        . " --verify-mode full"
        . " --sync false");
    my $creator = fork();
    die "fork: $!\n" unless defined $creator;
    if ($creator == 0) {
        open(STDOUT, '>', "$testdir/rpm-interrupt.log") or POSIX::_exit(1);
        open(STDERR, '>&', \*STDOUT) or POSIX::_exit(1);
        exec($pom_bin, 'mirror', 'snapshot', 'create', 'rpm-interrupt', '--max-downloads', '1')
            or POSIX::_exit(127);
    }
    my @partial;
    for (1 .. 250) {
        @partial = glob("$interrupt_dir/*.tmp/Packages/common-1.0-1.noarch.rpm");
        last if @partial;
        Time::HiRes::sleep(0.02);
    }
    ok(@partial == 1, "completed RPM is linked while a later download is pending");
    my $partial_inode = @partial ? (stat($partial[0]))[1] : undef;
    Time::HiRes::sleep(0.3);
    kill('KILL', $creator);
    waitpid($creator, 0);
    my $released = 0;
    for (1 .. 250) {
        if (sysopen(my $fh, $blocked, POSIX::O_WRONLY | POSIX::O_NONBLOCK)) {
            close($fh);
            $released = 1;
            last;
        }
        last if $! != POSIX::ENXIO;
        Time::HiRes::sleep(0.02);
    }
    ok($released, "the later RPM request was stalled");
    unlink($blocked) or die "unlink: $!\n";
    rename("$blocked.saved", $blocked) or die "rename: $!\n";
    $out = pom_ok("mirror snapshot create rpm-interrupt --max-downloads 1");
    like($out, qr/Downloading 1 RPM package\(s\)/, "retry downloads only the missing RPM");
    my ($resumed) = pom_ok("mirror snapshot list rpm-interrupt") =~ /^- (\S+)/m;
    my $resumed_inode = (stat("$interrupt_dir/$resumed/Packages/common-1.0-1.noarch.rpm"))[1];
    ok($partial_inode && $resumed_inode && $partial_inode == $resumed_inode,
        "retry reuses the RPM linked before interruption");
    pom_ok("config mirror remove --id rpm-interrupt --remove-data true");

    my $common_inode = (stat("$rpm_dir/$rpm_snap1/Packages/common-1.0-1.noarch.rpm"))[1];
    add_rpm_package('demo', '1.1-1');
    add_rpm_package('brand', '1.0-1');
    advance_time();
    $out = pom_ok("mirror snapshot create rpm-test --dry-run");
    like($out, qr/\(dry-run\) GET missing/, "dry run reports uncached RPM packages");
    advance_time();
    pom_ok("mirror snapshot create rpm-test");
    my @rpm_snaps = pom_ok("mirror snapshot list rpm-test") =~ /^- (\S+)/mg;
    my $rpm_snap2 = $rpm_snaps[-1];
    ok(
        (stat("$rpm_dir/$rpm_snap2/Packages/common-1.0-1.noarch.rpm"))[1] == $common_inode,
        "unchanged noarch RPM is reused from the pool",
    );

    my $diff = pom_json("mirror snapshot diff rpm-test '$rpm_snap1' '$rpm_snap2' --packages");
    is_deeply(
        $diff->{binary}->{added},
        [{
            name => 'brand:x86_64',
            'old-versions' => [],
            'new-versions' => ['1.0-1'],
        }],
        "RPM package diff reports a newly added package",
    );
    is_deeply(
        $diff->{binary}->{changed},
        [{
            name => 'demo:x86_64',
            'old-versions' => ['1.0-1'],
            'new-versions' => ['1.0-1', '1.1-1'],
        }],
        "RPM package diff reports an EVR change",
    );
    pom_ok("config mirror update --id rpm-test --repository-type apt --repository '$repo'");
    pom_fails(
        "mirror snapshot diff rpm-test '$rpm_snap1' '$rpm_snap2' --packages",
        "RPM snapshots are rejected when the mirror is configured for APT",
        qr/does not match configured repository type 'apt'/,
    );
    pom_ok("config mirror update --id rpm-test --repository-type rpm-md"
        . " --repository '$rpm_repo'");

    pom_ok("config mirror add"
        . " --id rpm-unsigned-rejected"
        . " --repository-type rpm-md"
        . " --repository 'http://127.0.0.1:$port/rpm-unsigned'"
        . " --key-path '$rpm_key'"
        . " --architectures x86_64"
        . " --base-dir '$rpm_base'"
        . " --verify-mode full"
        . " --sync false");
    pom_fails(
        "mirror snapshot create rpm-unsigned-rejected",
        "unsigned RPM-MD metadata is rejected by default",
        qr/has no repomd\.xml\.asc signature/,
    );
    pom_ok("config mirror remove --id rpm-unsigned-rejected --remove-data true");

    pom_ok("config mirror add"
        . " --id rpm-unsigned"
        . " --repository-type rpm-md"
        . " --repository 'http://127.0.0.1:$port/rpm-unsigned'"
        . " --architectures x86_64"
        . " --base-dir '$rpm_base'"
        . " --allow-unsigned-metadata true"
        . " --verify-mode full"
        . " --sync false");
    $out = pom_ok("mirror snapshot create rpm-unsigned --dry-run");
    like($out, qr/accepting unsigned RPM-MD metadata/, "unsigned metadata requires and honors opt-in");
    pom_ok("config mirror remove --id rpm-unsigned --remove-data true");

    pom_ok("config mirror add"
        . " --id rpm-wrong-key"
        . " --repository-type rpm-md"
        . " --repository '$rpm_repo'"
        . " --key-path '$testdir/fixture/keys/test-wrong-key.pub'"
        . " --architectures x86_64"
        . " --base-dir '$rpm_base'"
        . " --verify-mode full"
        . " --sync false");
    pom_fails(
        "mirror snapshot create rpm-wrong-key",
        "invalid RPM-MD signatures fail",
        qr/No valid signature found/,
    );
    pom_ok("config mirror remove --id rpm-wrong-key --remove-data true");

    pom_ok("config mirror add"
        . " --id rpm-bad-package"
        . " --repository-type rpm-md"
        . " --repository 'http://127.0.0.1:$port/rpm-bad-package'"
        . " --key-path '$rpm_key'"
        . " --architectures x86_64"
        . " --base-dir '$testdir/rpm-bad-package-data'"
        . " --verify-mode full"
        . " --sync false");
    pom_fails(
        "mirror snapshot create rpm-bad-package",
        "RPM payload checksum mismatches fail",
        qr/SHA256 mismatch/,
    );
    pom_ok("config mirror remove --id rpm-bad-package --remove-data true");

    pom_ok("config mirror remove --id rpm-test --remove-data true");
};

subtest "snapshot creation" => sub {
    # the initial snapshot downloads everything, use it to exercise the threaded fetch path
    $out = pom_ok("mirror snapshot create test-mirror --max-downloads 4");
    like($out, qr/Rotating temp\. snapshot/, "snapshot created");
    like($out, qr/Updated 'last' symlink/, "latest symlink updated");
    like($out, qr/using \d+ threads/, "the threaded fetch path was actually used");

    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/1 snapshot\b/, "snapshot listed");
    ($snap1) = $out =~ /^- (\S+)/m;
    like($snap1 // '', qr/T/, "snapshot has timestamp format");

    ok(-d "$mirror_dir/$snap1", "snapshot dir exists");
    ok(-f "$mirror_dir/$snap1/dists/testing/Release", "release file exists");
    is(readlink("$mirror_dir/last"), $snap1, "last symlink points to snapshot");
    ok(-d "$base/.pool", "pool dir exists");

    # the listing says which snapshot the stable path serves, nobody should have to readlink
    like($out, qr/^- \Q$snap1\E \[last\]$/m, "the listing marks the latest symlink's target");
    my $data = pom_json("mirror snapshot list test-mirror");
    is(
        $data->{mirrors}->[0]->{'latest-symlink'}->{name},
        'last',
        "JSON listing names the symlink",
    );
    is($data->{mirrors}->[0]->{'latest-symlink'}->{snapshot}, $snap1, "and its target");
};

subtest "second snapshot + re-use" => sub {
    advance_time();

    # Packages are downloaded to files in a hidden directory before they go into the pool, see
    # the first creation above. What a crashed run leaves there cannot be resumed and goes.
    ok(!-e "$mirror_dir/.downloads", "the first creation left no download behind");
    make_path("$mirror_dir/.downloads");
    PVE::Tools::file_set_contents("$mirror_dir/.downloads/.tmp.1.1.verified", "partial");

    # The tree of a run that failed or was killed keeps the files it fetched safe from garbage
    # collection until the next run succeeds, which makes it obsolete.
    my $stale = "$mirror_dir/2020-01-01T00:00:00Z.tmp";
    make_path("$stale/dists");
    PVE::Tools::file_set_contents("$stale/dists/Release", "interrupted\n");
    pom_ok("mirror snapshot create test-mirror --dry-run");
    ok(-d $stale, "a dry run leaves the tree of an interrupted run alone");

    $out = pom_ok("mirror snapshot create test-mirror");
    like($out, qr/Rotating temp\. snapshot/, "second snapshot created");
    ok(!-e "$mirror_dir/.downloads", "a partial download of a crashed run is removed");
    ok(!-e $stale, "and the tree of the interrupted run");
    like(
        $out,
        qr/Removed "2020-01-01T00:00:00Z\.tmp", left behind by an interrupted/,
        "saying so",
    );

    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/2 snapshots/, "two snapshots listed");
    my @snaps = $out =~ /^- (\S+)/mg;
    $snap2 = $snaps[-1];
    is(readlink("$mirror_dir/last"), $snap2, "last symlink updated to newest");

    # the unchanged Release file must be hardlink-shared (same inode) across both snapshots,
    # proving the pool re-used it rather than re-fetching and storing a second copy
    my $ino1 = (stat("$mirror_dir/$snap1/dists/testing/Release"))[1];
    my $ino2 = (stat("$mirror_dir/$snap2/dists/testing/Release"))[1];
    ok($ino1 && $ino2, "Release files present in both snapshots");
    is($ino2, $ino1, "unchanged Release is hardlink-shared between snapshots (pool re-use)");
};

subtest "named snapshots" => sub {
    $out = pom_ok("mirror snapshot name test-mirror '$snap1' my-name");
    is(readlink("$mirror_dir/my-name"), $snap1, "named symlink created");

    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/my-name/, "list shows name");

    pom_ok("mirror snapshot name test-mirror '$snap2' latest-good");
    is(readlink("$mirror_dir/latest-good"), $snap2, "second name created");

    pom_fails(
        "mirror snapshot name test-mirror '$snap1' my-name", "duplicate name rejected",
    );
    pom_fails(
        "mirror snapshot name test-mirror '$snap1' last",
        "latest-symlink name rejected",
        qr/collides with the latest-symlink name/,
    );
    # The name is reserved for the symlink even while none exists on disk, as right after a
    # removal of the last snapshot: a pin under it would be taken for the symlink later.
    my $last_target = readlink("$mirror_dir/last");
    unlink("$mirror_dir/last") or die "unlink: $!\n";
    pom_fails(
        "mirror snapshot name test-mirror '$snap1' last",
        "latest-symlink name rejected without an existing symlink",
        qr/collides with the latest-symlink name/,
    );
    ok(!-e "$mirror_dir/last", "and no pin was created under it");
    symlink($last_target, "$mirror_dir/last") or die "symlink: $!\n";
    pom_fails(
        "mirror snapshot unname test-mirror last",
        "unnaming the latest-symlink rejected",
    );
    ok(-l "$mirror_dir/last", "latest symlink still present after rejected unname");

    $out = pom_ok("mirror snapshot unname test-mirror my-name");
    ok(!-l "$mirror_dir/my-name", "named symlink removed");

    # A pinned name must not become the latest-symlink name, whichever update brings that
    # about: the transition would then delete the user's pin outright.
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink-name latest-good",
        "claiming a pinned name as latest-symlink-name is rejected",
    );
    pom_ok("config mirror update --id test-mirror --latest-symlink false");
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink true --latest-symlink-name latest-good",
        "re-enabling cannot claim a pinned name either",
    );
    is(readlink("$mirror_dir/latest-good"), $snap2, "the pinned name survived both attempts");
    pom_ok("config mirror update --id test-mirror --latest-symlink true");

    # A name pinned while the symlink was disabled blocks re-enabling it, for the same reason.
    pom_ok("config mirror update --id test-mirror --latest-symlink false");
    pom_ok("mirror snapshot name test-mirror '$snap2' last");
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink true",
        "re-enabling cannot claim a name pinned while it was off",
    );
    is(readlink("$mirror_dir/last"), $snap2, "the pinned name survived the rejected re-enable");
    pom_ok("mirror snapshot unname test-mirror last");
    pom_ok("config mirror update --id test-mirror --latest-symlink true");
};

subtest "snapshot create with --name" => sub {
    advance_time();

    $out = pom_ok("mirror snapshot create test-mirror --name tagged");
    like($out, qr/Created snapshot name 'tagged'/, "create with name succeeded");

    $out = pom_ok("mirror snapshot list test-mirror");
    ($snap3) = $out =~ /(\S+)\s+\(tagged\)/;
    is(readlink("$mirror_dir/tagged"), $snap3 // '', "tagged symlink created");

    # The configured latest-symlink name stays reserved for a run that leaves the symlink
    # alone: a pin under it would count as the latest symlink and be moved by the next regular
    # run, so it would not stay pinned as the name promised.
    advance_time();
    pom_fails(
        "mirror snapshot create test-mirror --latest-symlink false --name last",
        "the latest-symlink name is refused as a snapshot name even when skipping the symlink",
        qr/collides with the latest-symlink name/,
    );
    pom_ok("config mirror update --id test-mirror --latest-symlink-name weekly");
    advance_time();
    pom_fails(
        "mirror snapshot create test-mirror --latest-symlink false --name weekly",
        "a custom configured name is refused the same way",
        qr/collides with the latest-symlink name/,
    );
    ok(!-l "$mirror_dir/last", "the rename removed the old latest symlink");
    pom_ok("config mirror update --id test-mirror --latest-symlink-name last");
    is(readlink("$mirror_dir/last"), $snap3, "and renaming it back restored it");
};

subtest "snapshot diff" => sub {
    # snap1 and snap2 mirror the same unchanged repo, so the diff must be empty in all three
    # categories - a vacuous "the word file(s) appeared" check would pass even on a broken diff
    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap2'");
    like($out, qr/added 0 file/, "no files added between identical snapshots");
    like($out, qr/removed 0 file/, "no files removed between identical snapshots");
    like($out, qr/ 0 file\(s\) diff/, "no files changed between identical snapshots");

    my $data = pom_json("mirror snapshot diff test-mirror '$snap1' '$snap2'");
    is_deeply(
        $data,
        { added => [], removed => [], changed => [] },
        "JSON diff of identical snapshots is empty",
    );
};

subtest "snapshot diff --packages" => sub {
    pom_ok("config mirror update --id test-mirror --repository-type rpm-md"
        . " --repository '$rpm_repo'");
    pom_fails(
        "mirror snapshot diff test-mirror '$snap1' '$snap2' --packages",
        "APT snapshots are rejected when the mirror is configured for RPM-MD",
        qr/does not match configured repository type 'rpm-md'/,
    );
    pom_ok("config mirror update --id test-mirror --repository-type apt"
        . " --repository '$repo'");

    # identical snapshots have identical package indices
    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap2' --packages");
    like(
        $out,
        qr/Binary packages: 0 added, 0 removed, 0 changed/,
        "no package changes between identical snapshots",
    );

    # add a brand-new package and a second version of an existing one, then snapshot the
    # changed repository and diff the package sets against the original snapshot
    add_package('test-baz', '1.0-1');
    add_package('test-bar', '2.1-1');
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    $out = pom_ok("mirror snapshot list test-mirror");
    my @snaps = $out =~ /^- (\S+)/mg;
    my $snap_pkg = $snaps[-1];

    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap_pkg' --packages");
    like(
        $out,
        qr/Binary packages: 1 added, 0 removed, 1 changed/,
        "new and changed package detected",
    );
    like($out, qr/\+ test-baz:amd64 1\.0-1/, "new package listed as added");
    like(
        $out, qr/~ test-bar:amd64 2\.0-1 -> 2\.1-1/, "bumped package listed as changed",
    );

    my $data = pom_json("mirror snapshot diff test-mirror '$snap1' '$snap_pkg' --packages");
    is_deeply(
        $data->{binary}->{added},
        [{ 'name' => 'test-baz:amd64', 'old-versions' => [], 'new-versions' => ['1.0-1'] }],
        "JSON diff lists added binary package",
    );
    is_deeply(
        $data->{binary}->{changed},
        [{
            'name' => 'test-bar:amd64',
            'old-versions' => ['2.0-1'],
            'new-versions' => ['2.1-1'],
        }],
        "JSON diff lists changed binary package",
    );
    is_deeply($data->{source}->{added}, [], "JSON diff lists no source changes");

    # The file-level diff of the same pair is checked here rather than in the "snapshot diff"
    # subtest because that one compares two identical snapshots. Changed entries report the
    # size *difference*, which is zero whenever content changed at constant size, so they must
    # not be labelled as a file size.
    $data = pom_json("mirror snapshot diff test-mirror '$snap1' '$snap_pkg'");

    # the added/removed lists must actually be populated - the earlier checks all compare two
    # identical snapshots, so an implementation that never fills them would pass those
    my @added = sort map { $_->{path} } $data->{added}->@*;
    my @removed = sort map { $_->{path} } $data->{removed}->@*;
    ok((grep { m{/test-baz_1\.0-1_amd64\.deb$} } @added), "new package file listed as added");
    ok(
        (grep { m{/test-bar_2\.1-1_amd64\.deb$} } @added),
        "new version of an existing package listed as added",
    );
    ok(
        (grep { m{/test-bar_2\.0-1_amd64\.deb$} } @removed),
        "superseded package file listed as removed",
    );
    ok($data->{added}->[0]->{size} > 0, "added file entries report a real size");

    # changed entries carry the absolute size DIFFERENCE, not a size; assert the value against
    # the two files on disk rather than merely that the key exists
    my %changed = map { $_->{path} => $_->{'size-difference'} } $data->{changed}->@*;
    my $idx = 'dists/testing/main/binary-amd64/Packages';
    my $old_size = -s "$mirror_dir/$snap1/$idx";
    my $new_size = -s "$mirror_dir/$snap_pkg/$idx";
    is(
        $changed{$idx},
        abs($new_size - $old_size),
        "changed entry reports the absolute size difference",
    );
    ok(!exists $data->{changed}->[0]->{size}, "changed file entries carry no bare file size");

    # some repository build tools ship only compressed indices; simulate that by dropping the
    # plain index from the new snapshot and check the diff falls back to Packages.gz
    my $index_dir = "$mirror_dir/$snap_pkg/dists/testing/main/binary-amd64";
    my $plain = PVE::Tools::file_get_contents("$index_dir/Packages");
    unlink("$index_dir/Packages") or die "unlink Packages: $!\n";
    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap_pkg' --packages");
    like(
        $out,
        qr/Binary packages: 1 added, 0 removed, 1 changed/,
        "diff falls back to a compressed index",
    );

    # a repository may publish its index as .lzma only, which the Release file parser accepts,
    # so the diff has to read that variant as well instead of reporting an empty package set
    for my $leftover (glob("$index_dir/Packages.*")) {
        unlink($leftover) or die "unlink $leftover: $!\n";
    }
    open(my $pipe, '|-', "xz --format=lzma -c > '$index_dir/Packages.lzma'")
        or die "spawn xz: $!\n";
    print {$pipe} $plain;
    close($pipe) or die "xz failed\n";
    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap_pkg' --packages");
    like(
        $out,
        qr/Binary packages: 1 added, 0 removed, 1 changed/,
        "diff reads an lzma-only index",
    );

    # and a snapshot without any index tree is an error rather than a repository that lost
    # every one of its packages
    my $broken = "$mirror_dir/broken-snapshot";
    rename("$mirror_dir/$snap_pkg", $broken) or die "rename: $!\n";
    mkdir("$mirror_dir/$snap_pkg") or die "mkdir: $!\n";
    pom_fails(
        "mirror snapshot diff test-mirror '$snap1' '$snap_pkg' --packages",
        "a snapshot without a dists tree is reported as incomplete",
        qr/no 'dists' directory, it looks incomplete/,
    );
    rmdir("$mirror_dir/$snap_pkg") or die "rmdir: $!\n";
    rename($broken, "$mirror_dir/$snap_pkg") or die "rename back: $!\n";

    # drop the extra snapshot again so later snapshot-count assertions are unaffected; it is the
    # newest, so this also exercises re-pointing the latest symlink on removal
    $data = pom_json("mirror snapshot remove test-mirror '$snap_pkg'");
    is($data->{'latest-symlink'}, $snap3, "JSON removal reports re-pointed latest symlink");
    is(
        readlink("$mirror_dir/last") // 'MISSING',
        $snap3,
        "latest symlink re-pointed to newest remaining snapshot",
    );
};

subtest "snapshot removal" => sub {
    my $data = pom_json("mirror snapshot remove test-mirror '$snap2'");
    is_deeply($data->{'removed-names'}, ['latest-good'],
        "JSON removal reports cleaned-up name");
    ok(!exists $data->{'latest-symlink'}, "latest symlink untouched, not reported");
    ok(!exists $data->{'cleanup-errors'}, "a clean removal lists no cleanup errors");
    ok(!-l "$mirror_dir/latest-good", "named symlink cleaned up on remove");

    $out = pom_ok("mirror snapshot list test-mirror");
    unlike($out, qr/\Q$snap2\E/, "removed snapshot gone from list");

    my $last_target = readlink("$mirror_dir/last") // 'MISSING';
    is($last_target, $snap3, "latest symlink untouched when removing a non-latest snapshot");

    pom_fails(
        "mirror snapshot remove test-mirror '2000-01-01T00:00:00Z'",
        "removing a snapshot that does not exist fails",
        qr/snapshot '2000-01-01T00:00:00Z' does not exist/,
    );
};

subtest "verify pool" => sub {
    # Count distinct pool inodes (a file linked under both sha256/ and sha512/ is one inode), so
    # the assertion pins the real verified count - a verifier regressed to a no-op would print
    # "0 verified" and fail this, unlike a bare \d+ match.
    my %inodes;
    for my $f (
        grep { -f $_ && $_ !~ m{/\.[^/]*$} }
        glob("$base/.pool/sha256/* $base/.pool/sha512/*")
    ) {
        $inodes{ (stat($f))[1] } = 1;
    }
    my $n = scalar keys %inodes;
    ok($n > 0, "pool has checksum files to verify");

    $out = pom_ok("mirror verify test-mirror");
    like(
        $out,
        qr/Total: $n verified, 0 failed/,
        "full verify checks every pool inode, none failed",
    );
    like($out, qr/^checksum-verifying $n pool files/m, "default mode reads and verifies");

    $out = pom_ok("mirror verify test-mirror --mode size");
    like(
        $out,
        qr/Total: $n verified, 0 failed/,
        "size verify checks every pool inode, none failed",
    );
    like($out, qr/^checking $n pool files/m, "size mode skips the checksum read");

    pom_fails(
        "mirror verify test-mirror --mode none",
        "verify rejects 'none' mode",
        qr/'mode'/,
    );

    # A same-length byte flip: full mode has to find it and fail the command, size mode cannot.
    my ($victim) = grep { -f $_ && $_ !~ m{/\.[^/]*$} } glob("$base/.pool/sha256/*");
    open(my $fh, '+<', $victim) or die "open $victim: $!\n";
    sysread($fh, my $byte, 1) or die "read: $!\n";
    sysseek($fh, 0, 0);
    syswrite($fh, chr(ord($byte) ^ 0xff)) or die "write: $!\n";
    $out = pom_fails(
        "mirror verify test-mirror",
        "full verify fails on a damaged file",
        qr/1 file\(s\) failed verification/,
    );
    like($out, qr/Total: \d+ verified, 1 failed/, "and counts it");
    my $damaged = pom_json("mirror verify test-mirror", noerr => 1);
    is($damaged->{failed}, 1, "the JSON document counts it too");
    pom_ok("mirror verify test-mirror --mode size");
    sysseek($fh, 0, 0);
    syswrite($fh, $byte) or die "write: $!\n";
    close($fh);

    # the per-file progress goes to stderr, so the document on stdout stays parseable
    my $data = pom_json("mirror verify test-mirror --mode size");
    is($data->{failed}, 0, "JSON verify reports no failures");
    is($data->{errors}, 0, "JSON verify reports no unopenable pools");
    is($data->{verified}, $n, "JSON verify checked every pool inode");
    is($data->{pools}->[0]->{id}, 'test-mirror', "JSON verify has a per-pool entry");
    is($data->{pools}->[0]->{verified}, $data->{verified}, "per-pool count matches the total");
};

subtest "gc reclaims stale publish tempfile" => sub {
    # Simulate a crash inside publish_pool_file_exclusive between the link(2) and the temp
    # unlink: a `.tmp.` hardlink left next to a real pool inode. It inflates the inode's link
    # count, which without an explicit sweep would make the entry permanently uncollectable.
    my @pool_files =
        grep { -f $_ && $_ !~ m{/\.[^/]*$} } glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    ok(@pool_files > 0, "pool has checksum files");
    my $victim = $pool_files[0];
    my ($dir, $hex) = $victim =~ m{^(.*)/([^/]+)$};
    my $tmp = "$dir/.tmp.99999.0.$hex";
    ok(link($victim, $tmp), "injected stale tempfile hardlink");

    $out = pom_ok("mirror gc test-mirror");
    like($out, qr/stale tempfile/, "gc reports sweeping the stale tempfile");
    ok(!-e $tmp, "stale tempfile removed by gc");
};

subtest "garbage collection" => sub {
    # Inject a genuine orphan: a validly-named (64-hex) pool checksum file referenced by no
    # snapshot. With link count 1 it must be collected - a bare qr/Removed/ would pass even on
    # "Removed 0 files", so assert the orphan itself is gone.
    my $orphan = "$base/.pool/sha256/" . ("0" x 64);
    open(my $fh, '>', $orphan) or die "open orphan: $!\n";
    print {$fh} "orphan payload";
    close($fh);

    $out = pom_ok("mirror gc test-mirror");
    like($out, qr/Removing/, "gc reports removing the orphan");
    ok(!-e $orphan, "gc collected the orphaned pool file");

    # everything was just collected, so a JSON-mode rerun must report a clean no-op
    my $data = pom_json("mirror gc test-mirror");
    is($data->{'removed-files'}, 0, "JSON gc reports zero removed files");
    is($data->{'removed-bytes'}, 0, "JSON gc reports zero removed bytes");
    is($data->{errors}, 0, "JSON gc reports zero errors");
    is($data->{mirrors}->[0]->{id}, 'test-mirror', "JSON gc has per-mirror entry");

    # A GC that actually removes something must keep its per-file log off stdout, or the JSON
    # document is unparseable. pom_json reads stdout only, so it fails outright on a leak.
    my $link_orphan = "$mirror_dir/orphan-link";
    open($fh, '>', "$base/.pool/sha256/" . ("1" x 64)) or die "open orphan: $!\n";
    print {$fh} "orphan payload";
    close($fh);
    link("$base/.pool/sha256/" . ("1" x 64), $link_orphan) or die "link orphan: $!\n";
    unlink("$base/.pool/sha256/" . ("1" x 64)) or die "unlink orphan: $!\n";

    $data = pom_json("mirror gc test-mirror");
    is($data->{'removed-files'}, 1, "JSON gc stays parseable while reporting a removal");
    ok(!-e $link_orphan, "gc collected the orphaned link");

    # A scheduled collection over all mirrors has to fail when one pool could not be collected,
    # or nobody ever learns about it. A pool file whose name is the right length but not hex
    # makes the pool scan fail.
    my $bogus = "$base/.pool/sha256/" . ('z' x 64);
    open($fh, '>', $bogus) or die "open $bogus: $!\n";
    close($fh);
    pom_fails(
        "mirror gc",
        "the all-mirrors collection fails when a pool cannot be collected",
        qr/failed to collect 1 pool\(s\)/,
    );
    unlink($bogus) or die "unlink $bogus: $!\n";
    pom_ok("mirror gc");
};

subtest "a mirror without its link directory is restored" => sub {
    # Garbage collection in older versions removed a mirror's link directory once it was empty,
    # and so did every removal with --remove-data, which then failed and kept the entry. Such a
    # mirror must neither fail the collection of all mirrors nor its own removal.
    my $lbase = "$testdir/linkdir";
    pom_ok("config mirror add"
        . " --id linkdir-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$lbase'"
        . " --verify false"
        . " --sync false");
    rmdir("$lbase/linkdir-mirror") or die "rmdir: $!\n";
    # listing all mirrors still shows the others, but has to fail over the one it cannot list
    $out = pom_fails(
        "mirror snapshot list",
        "listing all mirrors fails while one of them cannot be listed",
        qr/Failed to list snapshots for linkdir-mirror/,
    );
    like($out, qr/^test-mirror \(\d+ snapshots?\):$/m, "but still lists the others");
    my $listed = pom_json("mirror snapshot list", noerr => 1);
    ok((grep { $_->{id} eq 'test-mirror' } $listed->{mirrors}->@*),
        "also in the JSON document");
    pom_ok("mirror gc");
    ok(-d "$lbase/linkdir-mirror", "the collection put the link directory back");

    rmdir("$lbase/linkdir-mirror") or die "rmdir: $!\n";
    pom_ok("config mirror remove --id linkdir-mirror --remove-data true");
    unlike(pom_ok("config mirror list"), qr/linkdir-mirror/, "and the removal went through");

    # An operation running alongside the removal can put the link directory back, empty, which
    # must not keep the mirror from being added again.
    mkdir("$lbase/linkdir-mirror") or die "mkdir: $!\n";
    pom_ok("config mirror add"
        . " --id linkdir-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$lbase'"
        . " --verify false"
        . " --sync false");
    like(
        pom_ok("config mirror list"),
        qr/linkdir-mirror/,
        "an empty link directory is taken over",
    );
    pom_ok("config mirror remove --id linkdir-mirror --remove-data true");
};

subtest "dry run" => sub {
    $out = pom_ok("mirror snapshot create test-mirror --dry-run");
    unlike($out, qr/Rotating temp\. snapshot/, "dry run does not rotate");

    $out = pom_ok("mirror snapshot list test-mirror");
    # the heading is singular for a single snapshot, so match either form
    ($snap_count) = $out =~ /(\d+) snapshots?/;
    is($snap_count, 2, "dry run did not create snapshot");
};

subtest "config update" => sub {
    pom_ok("config mirror update --id test-mirror --latest-symlink false");
    $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
    like($out, qr/"latest-symlink": false/, "config updated");

    # disabling must take the now-unmaintained symlink with it, leaving it behind would strand
    # a link that nothing updates again
    ok(!-l "$mirror_dir/last", "disabling removed the latest symlink");

    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    ok(!-l "$mirror_dir/last", "symlink stays gone while disabled");

    pom_ok("config mirror update --id test-mirror --latest-symlink true");
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    ok(-l "$mirror_dir/last", "re-enabling recreates the latest symlink");

    # renaming must MOVE the symlink: dropping it would leave the mirror without the stable
    # path the feature exists for until the next snapshot creation, and a stranded old name is
    # no longer the configured one and would start being reported as a pinned snapshot name
    my $target_before = readlink("$mirror_dir/last");
    pom_ok("config mirror update --id test-mirror --latest-symlink-name current");
    ok(!-l "$mirror_dir/last", "renaming removed the old latest symlink");
    is(
        readlink("$mirror_dir/current"),
        $target_before,
        "renamed symlink still points at the same snapshot, with no create in between",
    );
    $out = pom_ok("mirror snapshot list test-mirror");
    unlike($out, qr/\(last\)/, "old latest symlink is not left behind as a pinned name");
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    ok(-l "$mirror_dir/current", "renamed latest symlink is maintained");
    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/ \[current\]$/m, "the listing marks the renamed symlink's target");
    my $data = pom_json("mirror snapshot list test-mirror");
    is($data->{mirrors}->[0]->{id}, 'test-mirror', "JSON snapshot list carries the mirror id");
    is(
        $data->{mirrors}->[0]->{'latest-symlink'}->{name},
        'current',
        "JSON listing has the new name",
    );
    ok(scalar($data->{mirrors}->[0]->{snapshots}->@*) > 0, "JSON snapshot list has snapshots");
    ok(
        (grep { $_->{name} eq 'tagged' } $data->{mirrors}->[0]->{names}->@*),
        "JSON snapshot list reports pinned names",
    );

    pom_ok("config mirror update --id test-mirror --latest-symlink-name last");
    ok(!-l "$mirror_dir/current", "renaming back removed the intermediate symlink");
    ok(-l "$mirror_dir/last", "renaming back restored the original name");

    # a no-op transition must not claim to have removed anything
    $out = pom_ok("config mirror update --id test-mirror --sync false");
    unlike($out, qr/symlink/, "an unrelated update says nothing about the symlink");

    # Deleting a property returns it to its default, for the symlink name with the same move a
    # rename does.
    pom_ok("config mirror update --id test-mirror --latest-symlink-name current");
    $out = pom_ok("config mirror update --id test-mirror --delete latest-symlink-name");
    like(
        $out,
        qr/Renamed 'current' symlink to 'last'/,
        "deleting the name moves the symlink back",
    );
    ok(-l "$mirror_dir/last" && !-l "$mirror_dir/current", "to the default name");
    # later subtests expect the name set explicitly, as it was
    pom_ok("config mirror update --id test-mirror --latest-symlink-name last");
    pom_ok("config mirror update --id test-mirror --skip-packages 'nothing-*'");
    pom_ok("config mirror update --id test-mirror --delete skip-packages");
    unlike(
        pom_ok("config mirror show --id test-mirror --output-format json-pretty"),
        qr/skip-packages/,
        "and removes a deleted property from the entry",
    );

    pom_ok("config mirror update --id test-mirror --use-subscription pve");
    like(
        pom_ok("config mirror show --id test-mirror --output-format json-pretty"),
        qr/"use-subscription": "pve"/,
        "an update sets use-subscription",
    );
    pom_ok("config mirror update --id test-mirror --delete use-subscription");
    unlike(
        pom_ok("config mirror show --id test-mirror --output-format json-pretty"),
        qr/use-subscription/,
        "and a deletion removes it again",
    );

    pom_fails(
        "config mirror update --id test-mirror --skip-packages 'x-*' --delete skip-packages",
        "setting and deleting a property at once is refused",
        qr/cannot set and delete "skip-packages" in the same update/,
    );
    pom_fails(
        "config mirror update --id test-mirror --request-timeout 604801",
        "a request timeout beyond a week is refused",
        qr/604800/,
    );
    unlike(
        pom_ok("config mirror show --id test-mirror --output-format json-pretty"),
        qr/skip-packages|request-timeout/,
        "neither changed anything",
    );
};

subtest "corrupt pool file is repaired in place" => sub {
    # Damaged content must be rewritten through the inode the pool already has. Publishing a
    # replacement instead would leave every snapshot that links the file pointing at an inode
    # the pool no longer knows, which the next garbage collection deletes out of those older
    # snapshots even though they were never part of the repair.
    # test-foo is never superseded by a later subtest, so the current index still references
    # it and a new snapshot actually looks at its pool entry
    my ($deb) = grep { -f $_ } glob("$mirror_dir/$snap1/pool/main/test-foo_*.deb");
    ok($deb, "the first snapshot has the test-foo package");
    my $ino = (stat($deb))[1];
    my $good = PVE::Tools::file_get_contents($deb);

    my ($pool_file) =
        grep { -f $_ && (stat($_))[1] == $ino } glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    ok($pool_file, "found the pool entry backing that package");

    # truncating write, so the corruption lands in the shared inode rather than a new one
    open(my $fh, '>', $pool_file) or die "open $pool_file: $!\n";
    print $fh "corrupted\n";
    close($fh);
    isnt(PVE::Tools::file_get_contents($deb), $good, "the older snapshot now sees the damage");

    pom_ok("config mirror update --id test-mirror --verify-mode full");
    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror");
    like($out, qr/Repairing damaged pool file/, "the damage was found and repaired");
    is((stat($pool_file))[1], $ino, "the repair kept the pool inode");
    is(
        PVE::Tools::file_get_contents($deb),
        $good,
        "the older snapshot has correct content again",
    );

    pom_ok("mirror gc test-mirror");
    ok(-f $deb, "the repaired file survives garbage collection");
    is(PVE::Tools::file_get_contents($deb), $good,
        "and still has the right content afterwards");
    # An index reaches the pool through a different path than a package: snapshot creation
    # serves it from a shortcut that reads the stored copy directly, and that shortcut has to
    # fetch a damaged index again rather than fail the whole run on it.
    #
    # The newest snapshot, not the first one: its index is the one a new snapshot creation
    # looks up again.
    $out = pom_ok("mirror snapshot list test-mirror");
    my @all_snaps = $out =~ /^- (\S+)/mg;
    my $latest = $all_snaps[-1];
    my $index = "$mirror_dir/$latest/dists/testing/main/binary-amd64/Packages";
    ok(-f $index, "the newest snapshot has an uncompressed index");
    my $index_ino = (stat($index))[1];
    my $index_good = PVE::Tools::file_get_contents($index);
    my ($index_pool) = grep { -f $_ && (stat($_))[1] == $index_ino }
        glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    ok($index_pool, "found the pool entry backing the index");

    open(my $index_fh, '>', $index_pool) or die "open $index_pool: $!\n";
    print $index_fh "corrupted index\n";
    close($index_fh);

    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror");
    like(
        $out,
        qr/failed verification, fetching it again/,
        "the damaged index is reported, not fatal",
    );
    is((stat($index_pool))[1], $index_ino, "the index repair kept the pool inode");
    is(
        PVE::Tools::file_get_contents($index),
        $index_good,
        "the snapshot that already linked the index is correct again",
    );

    pom_ok("mirror gc test-mirror");
    is(
        PVE::Tools::file_get_contents($index),
        $index_good,
        "and the repaired index survives garbage collection",
    );

    # Without verification a stored compressed index is used unchecked, and only reading it
    # shows damage. It has to be fetched again then, rather than fail this and every following
    # creation.
    {
        pom_ok("config mirror update --id test-mirror --verify-mode none");
        my $gz = "$index.gz";
        my $gz_ino = (stat($gz))[1];
        my $gz_good = PVE::Tools::file_get_contents($gz);
        my ($gz_pool) = grep { -f $_ && (stat($_))[1] == $gz_ino }
            glob("$base/.pool/sha256/* $base/.pool/sha512/*");
        ok($gz_pool, "found the pool entry backing the compressed index");
        my $flipped = $gz_good;
        my $at = length($flipped) >> 1;
        substr($flipped, $at, 1) = chr(ord(substr($flipped, $at, 1)) ^ 0xff);
        open(my $flip_fh, '+<', $gz_pool) or die "open $gz_pool: $!\n";
        print {$flip_fh} $flipped;
        close($flip_fh);
        advance_time();
        $out = pom_ok("mirror snapshot create test-mirror");
        like($out, qr/is unusable, fetching it again/,
            "an unverified damaged index is fetched");
        is((stat($gz_pool))[1], $gz_ino, "into the inode it had");
        is(PVE::Tools::file_get_contents($gz), $gz_good, "repairing it for the older snapshot");
        pom_ok("config mirror update --id test-mirror --verify-mode full");
    }

    # Size mode has to check the indices too, not only the packages listed in them: a truncated
    # uncompressed index is a complete-looking list of fewer packages, and an empty compressed
    # one gets linked into the snapshot without ever being read.
    pom_ok("config mirror update --id test-mirror --verify-mode size");
    $out = pom_ok("mirror snapshot list test-mirror");
    @all_snaps = $out =~ /^- (\S+)/mg;
    $latest = $all_snaps[-1];
    $index = "$mirror_dir/$latest/dists/testing/main/binary-amd64/Packages";
    my $gz = "$index.gz";
    $index_ino = (stat($index))[1];
    my $gz_ino = (stat($gz))[1];
    $index_good = PVE::Tools::file_get_contents($index);
    my $gz_good = PVE::Tools::file_get_contents($gz);
    my @stanzas = split(/\n\n/, $index_good);
    cmp_ok(scalar(@stanzas), '>', 1, "the index lists more than one package");
    ($index_pool) = grep { -f $_ && (stat($_))[1] == $index_ino }
        glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    my ($gz_pool) = grep { -f $_ && (stat($_))[1] == $gz_ino }
        glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    ok($index_pool && $gz_pool, "found the pool entries backing both index forms");
    # truncating writes, so the damage lands in the shared inodes rather than in new ones
    open(my $trunc_fh, '>', $index_pool) or die "open $index_pool: $!\n";
    print {$trunc_fh} "$stanzas[0]\n\n";
    close($trunc_fh);
    open(my $empty_fh, '>', $gz_pool) or die "open $gz_pool: $!\n";
    close($empty_fh);

    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror");
    my @repairs = $out =~ /(Repairing damaged pool file)/g;
    is(scalar(@repairs), 2, "size mode repaired both index forms");
    is((stat($index_pool))[1], $index_ino, "the uncompressed index kept its inode");
    is((stat($gz_pool))[1], $gz_ino, "the compressed index kept its inode");
    is(
        PVE::Tools::file_get_contents($index),
        $index_good,
        "the older snapshot's uncompressed index is complete again",
    );
    is(
        PVE::Tools::file_get_contents($gz),
        $gz_good,
        "the older snapshot's compressed index is complete again",
    );
    my $new = (pom_ok("mirror snapshot list test-mirror") =~ /^- (\S+)/mg)[-1];
    is(
        PVE::Tools::file_get_contents(
            "$mirror_dir/$new/dists/testing/main/binary-amd64/Packages"),
        $index_good,
        "the new snapshot got the complete index, not the truncated one",
    );

    # Damage that keeps the size passes the size check, and only reading the index shows it. It
    # has to be fetched again then, rather than fail this and every following creation.
    my $flipped = PVE::Tools::file_get_contents($gz_pool);
    my $at = length($flipped) >> 1;
    substr($flipped, $at, 1) = chr(ord(substr($flipped, $at, 1)) ^ 0xff);
    open(my $flip_fh, '+<', $gz_pool) or die "open $gz_pool: $!\n";
    print {$flip_fh} $flipped;
    close($flip_fh);
    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror");
    like(
        $out,
        qr/is unusable, fetching it again/,
        "a damaged index of the right size is fetched",
    );
    is((stat($gz_pool))[1], $gz_ino, "into the inode it had");
    is(PVE::Tools::file_get_contents($gz), $gz_good, "repairing it for the older snapshot");

    # Indices that list no packages, like Contents, are linked without being read as long as
    # both forms pass the check. Once one of them fails it, the stored compressed copy is read
    # after all, and damage the check did not see has to get it fetched again as well.
    my $fixture_main = "$testdir/fixture/repo/dists/testing/main";
    PVE::Tools::file_set_contents(
        "$fixture_main/Contents-amd64",
        join('', map { "usr/share/doc/test-$_/README main/test-$_\n" } 1 .. 200),
    );
    run_command(['gzip', '-9', '-f', '-k', "$fixture_main/Contents-amd64"], quiet => 1);
    my $regenerate = sub {
        run_command(
            ['perl', "$script_dir/setup-test-repo.pl", "$testdir/fixture", '--regenerate'],
            quiet => 1,
        );
    };
    $regenerate->();
    # A dry run checks the new index without storing its decompressed form, which leaves the
    # real run below to decompress the compressed copy the dry run added to the pool.
    pom_ok("mirror snapshot create test-mirror --dry-run");
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    $new = (pom_ok("mirror snapshot list test-mirror") =~ /^- (\S+)/mg)[-1];
    my $contents = "$mirror_dir/$new/dists/testing/main/Contents-amd64";
    my $contents_good = PVE::Tools::file_get_contents($contents);
    my $contents_gz_good = PVE::Tools::file_get_contents("$contents.gz");
    my %pool_by_ino = map { (stat($_))[1] => $_ }
        grep { -f $_ } glob("$base/.pool/sha256/* $base/.pool/sha512/*");
    my $contents_pool = $pool_by_ino{ (stat($contents))[1] };
    my $contents_gz_pool = $pool_by_ino{ (stat("$contents.gz"))[1] };
    ok($contents_pool && $contents_gz_pool, "found the pool entries of both Contents forms");
    # a truncated uncompressed copy fails the size check, a flipped byte in the compressed one
    # does not
    truncate($contents_pool, 10) or die "truncate: $!\n";
    $flipped = PVE::Tools::file_get_contents($contents_gz_pool);
    $at = length($flipped) >> 1;
    substr($flipped, $at, 1) = chr(ord(substr($flipped, $at, 1)) ^ 0xff);
    open($flip_fh, '+<', $contents_gz_pool) or die "open $contents_gz_pool: $!\n";
    print {$flip_fh} $flipped;
    close($flip_fh);
    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror");
    like(
        $out,
        qr/cached '[^']*Contents-amd64\.gz' is unusable, fetching it again/,
        "a damaged Contents index is fetched again",
    );
    is(PVE::Tools::file_get_contents($contents), $contents_good, "which repairs both forms");
    is(PVE::Tools::file_get_contents("$contents.gz"), $contents_gz_good, "in place");

    # An index the Release file lists in compressed form only is stored as it is: nothing reads
    # it, and there is no reference to check a decompression against.
    unlink("$fixture_main/Contents-amd64") or die "unlink Contents: $!\n";
    $regenerate->();
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    $new = (pom_ok("mirror snapshot list test-mirror") =~ /^- (\S+)/mg)[-1];
    ok(
        -f "$mirror_dir/$new/dists/testing/main/Contents-amd64.gz",
        "an index listed in compressed form only is stored",
    );
    ok(!-e "$mirror_dir/$new/dists/testing/main/Contents-amd64",
        "without an uncompressed form");

    # later subtests expect the repository as it was
    unlink("$fixture_main/Contents-amd64.gz") or die "unlink Contents: $!\n";
    $regenerate->();
};

subtest "inconsistent repository metadata cannot corrupt the pool" => sub {
    # The pool is addressed by content, so data may only be filed under a digest it actually
    # has. A signed Release or Packages index does not guarantee that on its own: its entries
    # are independent of each other, and a stale or forged one would otherwise get data filed
    # under the digest of other content.
    pom_ok("config mirror update --id test-mirror --verify-mode full");
    $out = pom_ok("mirror snapshot list test-mirror");
    my @all_snaps = $out =~ /^- (\S+)/mg;
    my $latest = $all_snaps[-1];
    my $index = "$mirror_dir/$latest/dists/testing/main/binary-amd64/Packages";
    my $index_ino = (stat($index))[1];
    my $index_good = PVE::Tools::file_get_contents($index);

    # A new, correctly signed compressed index next to the old entry for the uncompressed one:
    # what the download decompresses to has the old entry's name but not its content.
    run_command(
        [
            'perl',
            "$script_dir/setup-test-repo.pl",
            "$testdir/fixture",
            '--add-package',
            'test-stale',
            '5.0-1',
            '--stale-uncompressed-index',
        ],
        quiet => 1,
    );
    advance_time();
    pom_fails(
        "mirror snapshot create test-mirror",
        "an index that does not match its uncompressed reference fails the run",
        qr/does not match the repository's reference for 'main\/binary-amd64\/Packages'/,
    );
    is(
        PVE::Tools::file_get_contents($index),
        $index_good,
        "the older snapshot's index is intact",
    );
    is((stat($index))[1], $index_ino, "and still the same inode");

    # The failed run left the new compressed index in the pool, next to the stale entry for the
    # uncompressed one, and so would a dry run or another mirror of the repository. Serving
    # those two cached copies must not skip the check the download went through.
    for my $what ('a dry run', 'a retry') {
        advance_time();
        pom_fails(
            "mirror snapshot create test-mirror" . ($what eq 'a dry run' ? ' --dry-run' : ''),
            "$what with both copies cached fails as well",
            qr/does not match the repository's reference for 'main\/binary-amd64\/Packages'/,
        );
    }
    is(
        PVE::Tools::file_get_contents($index),
        $index_good,
        "the older snapshot's index is intact",
    );

    add_package('test-stale', '5.0-2');
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    pass("a consistent repository works again");

    # A package advertising its own SHA512 next to the SHA256 of another package that is already
    # in the pool. Checking the download against the strongest digest only would accept it under
    # the other package's SHA256.
    my ($foo) = grep { -f $_ } glob("$mirror_dir/$snap1/pool/main/test-foo_*.deb");
    my $foo_good = PVE::Tools::file_get_contents($foo);
    my $foo_ino = (stat($foo))[1];
    run_command(
        [
            'perl',
            "$script_dir/setup-test-repo.pl",
            "$testdir/fixture",
            '--add-package',
            'test-mixed',
            '6.0-1',
            '--forge-sha256',
            'test-mixed',
            Digest::SHA::sha256_hex($foo_good),
        ],
        quiet => 1,
    );
    advance_time();
    pom_fails(
        "mirror snapshot create test-mirror",
        "a package whose digests belong to different files fails the run",
        qr/SHA(256|512) mismatch/,
    );
    is(
        PVE::Tools::file_get_contents($foo),
        $foo_good,
        "the package whose SHA256 was forged onto another one is intact",
    );
    is((stat($foo))[1], $foo_ino, "and still the same inode");

    add_package('test-mixed', '6.0-2');
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    pom_ok("config mirror update --id test-mirror --verify-mode size");
};

subtest "latest-symlink override on snapshot creation" => sub {
    my $before = readlink("$mirror_dir/last");
    advance_time();
    $out = pom_ok("mirror snapshot create test-mirror --latest-symlink false");
    unlike($out, qr/Updated 'last' symlink/, "the override skipped the symlink update");
    is(
        readlink("$mirror_dir/last"),
        $before,
        "the latest symlink stayed on the previous snapshot",
    );

    # The symlink name is a property of the mirror, not of a run: a name only one run maintained
    # would be left behind as a stray link, so there is no per-run name.
    pom_fails(
        "mirror snapshot create test-mirror --latest-symlink-name weekly",
        "there is no per-run symlink name",
        qr/latest-symlink-name/,
    );
    ok(!-l "$mirror_dir/weekly", "and nothing was created under that name");

    # Enabling per run has the same problem, so that is refused as well rather than laying a
    # trap for later runs.
    pom_ok("config mirror update --id test-mirror --latest-symlink false");
    advance_time();
    pom_fails(
        "mirror snapshot create test-mirror --latest-symlink true",
        "the symlink cannot be enabled per run while the configuration disables it",
        qr/disabled for mirror 'test-mirror'/,
    );
    ok(!-l "$mirror_dir/last", "no symlink appeared");
    pom_ok("config mirror update --id test-mirror --latest-symlink true");
    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    ok(-l "$mirror_dir/last", "enabled in the configuration, the symlink is back");
};

subtest "removal falls back to an older snapshot only" => sub {
    # A snapshot newer than the one the latest symlink serves exists only if its creation left the
    # symlink alone, which keeps it off the stable path on purpose. Removing the served snapshot
    # must not put that one on the stable path, but fall back to an older one, and remove the
    # symlink when there is none. Built by hand on a mirror of its own, the decision only needs
    # directories.
    my $fbase = "$testdir/fallback";
    pom_ok("config mirror add"
        . " --id fallback-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$fbase'"
        . " --verify false"
        . " --sync false");
    my $fdir = "$fbase/fallback-mirror";
    my ($s1, $s2, $t) =
        ('2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-03T00:00:00Z');
    make_path("$fdir/$s1", "$fdir/$s2", "$fdir/$t");
    symlink($s2, "$fdir/last") or die "symlink: $!\n";

    $out = pom_ok("mirror snapshot remove fallback-mirror $s2");
    like(
        $out,
        qr/Updated 'last' symlink -> \Q$s1\E/,
        "the symlink fell back to the older snapshot",
    );
    is(readlink("$fdir/last"), $s1, "not to the newer one kept off the stable path");

    # A symlink made by hand may use an absolute target for the same snapshot, which serves it
    # all the same, so the listing has to mark it and a removal has to handle it all the same.
    unlink("$fdir/last") or die "unlink: $!\n";
    symlink(abs_path("$fdir/$s1"), "$fdir/last") or die "symlink: $!\n";
    like(
        pom_ok("mirror snapshot list fallback-mirror"),
        qr/^- \Q$s1\E \[last\]$/m,
        "an absolute target is marked in the listing",
    );

    $out = pom_ok("mirror snapshot remove fallback-mirror $s1");
    like($out, qr/Removed 'last' symlink/, "without an older snapshot the symlink goes");
    ok(!-l "$fdir/last", "rather than serving the newer one");
    ok(-d "$fdir/$t", "which is still there");

    pom_ok("config mirror remove --id fallback-mirror --remove-data true");
};

subtest "source packages sharing an orig tarball are fetched once" => sub {
    # A Sources index lists the orig tarball under every revision of a source package it
    # carries. The pool is checked again right before each download, not only before the whole
    # batch, which is what keeps the second revision from fetching the tarball again.
    run_command(
        [
            'perl',
            "$script_dir/setup-test-repo.pl",
            "$testdir/fixture",
            '--add-source',
            'test-src',
            '1.0-1',
        ],
        quiet => 1,
    );
    run_command(
        [
            'perl',
            "$script_dir/setup-test-repo.pl",
            "$testdir/fixture",
            '--add-source',
            'test-src',
            '1.0-2',
        ],
        quiet => 1,
    );
    pom_ok("config mirror add"
        . " --id src-mirror"
        . " --repository 'deb-src http://127.0.0.1:$port testing main'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$base'"
        . " --verify-mode size"
        . " --sync false");
    advance_time();
    pom_ok("mirror snapshot create src-mirror");

    my $snap = readlink("$base/src-mirror/last") // 'MISSING';
    my $pool = "$base/src-mirror/$snap/pool/main";
    ok(
        -f "$pool/test-src_1.0-1.dsc" && -f "$pool/test-src_1.0-2.dsc",
        "both revisions are in the snapshot",
    );
    ok(-f "$pool/test-src_1.0.orig.tar.xz", "so is the shared orig tarball");
    my @orig_gets = PVE::Tools::file_get_contents($http_log) =~
        m{"GET /pool/main/test-src_1\.0\.orig\.tar\.xz }g;
    is(scalar(@orig_gets), 1, "the shared orig tarball was downloaded exactly once");

    pom_ok("config mirror remove --id src-mirror --remove-data true");
};

subtest "a stalled request runs into the configured timeout" => sub {
    # A stall like the one the lock subtest uses, left alone this time: only the request cap
    # ends it. The default grows with the file size and is far too long to wait for here, the
    # configured cap replaces it, and deleting the setting brings the default back.
    add_stalling_mirror('timeout-mirror', '--request-timeout 2');
    my $started = Time::HiRes::time();
    my ($rc, $timeout_out) = pom("mirror snapshot create timeout-mirror", noerr => 1);
    my $took = Time::HiRes::time() - $started;
    cmp_ok($rc, '>', 0, "the stalled creation fails");
    like($timeout_out, qr/timeout/i, "on the request timeout");
    cmp_ok($took, '<', 60, "rather than waiting for the default");

    pom_ok("config mirror update --id timeout-mirror --delete request-timeout");
    unlike(
        pom_ok("config mirror show --id timeout-mirror --output-format json-pretty"),
        qr/request-timeout/,
        "--delete resets the setting",
    );

    release_stalling_mirror('timeout-mirror');
    remove_stalling_mirror('timeout-mirror');
};

subtest "concurrent snapshot creation" => sub {
    # Snapshot creation takes shared pool locks so mirrors sharing a pool can run together.
    # That leaves the per-mirror parts unguarded, so a second creation for the same mirror has
    # to be turned away by a lock of its own.
    my $lockfile = "$base/.test-mirror.lck";
    ok(-e $lockfile, "the lock file sits next to the mirror dir, not inside it");
    ok(
        !-e "$mirror_dir/.test-mirror.lck",
        "nothing was placed where the pool scan would see it",
    );

    open(my $fh, '+<', $lockfile) or die "open $lockfile: $!\n";
    flock($fh, 2) or die "flock: $!\n";
    pom_fails(
        "mirror snapshot create test-mirror",
        "a second snapshot creation for the same mirror is refused",
        qr/another snapshot operation is probably still running/,
    );
    close($fh);

    advance_time();
    pom_ok("mirror snapshot create test-mirror");
    pass("snapshot creation works again once the lock is released");
};

subtest "snapshot creation finishes while the pool is shared" => sub {
    # A medium sync of another mirror on the same pool holds the shared pool lock for as long as
    # it copies. A creation has to finish alongside it rather than wait for the exclusive lock at
    # its very end, and fail there after all of its fetching.
    my $sbase = "$testdir/shared-pool";
    pom_ok("config mirror add"
        . " --id shared-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$sbase'"
        . " --verify false"
        . " --sync false");
    open(my $lock, '>>', "$sbase/.pool/.lock") or die "open: $!\n";
    flock($lock, 1) or die "flock: $!\n";
    $out = pom_ok("mirror snapshot create shared-mirror");
    like($out, qr/Rotating temp\. snapshot/, "the creation finished while the pool was shared");
    close($lock);
    pom_ok("config mirror remove --id shared-mirror --remove-data true");
};

subtest "snapshot lifecycle operations serialize per mirror" => sub {
    # Everything that changes which snapshots exist, or what the symlinks mean, decides what to
    # do from the mirror configuration and the current set of names. Two of them running at
    # once can therefore act on a state the other has already replaced: a removal classifying
    # names against a stale configuration deletes a renamed latest symlink as if it were an
    # ordinary name, and then finds nothing to re-point. They all take the per-mirror lock.
    my $lockfile = "$base/.test-mirror.lck";
    open(my $fh, '+<', $lockfile) or die "open $lockfile: $!\n";
    flock($fh, 2) or die "flock: $!\n";

    $out = pom_ok("mirror snapshot list test-mirror");
    my @snaps = $out =~ /^- (\S+)/mg;
    my $victim = $snaps[0];

    my $busy = qr/another snapshot operation is probably still running/;
    pom_fails(
        "mirror snapshot remove test-mirror '$victim'",
        "snapshot removal takes the per-mirror lock",
        $busy,
    );
    pom_fails(
        "mirror snapshot prune test-mirror --keep-last 1",
        "pruning takes the per-mirror lock",
        $busy,
    );
    pom_fails(
        "mirror snapshot name test-mirror '$victim' locked-out",
        "naming a snapshot takes the per-mirror lock",
        $busy,
    );
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink-name current",
        "a latest-symlink rename takes the per-mirror lock",
        $busy,
    );
    pom_fails(
        "config mirror remove --id test-mirror --remove-data true",
        "removing the whole mirror takes the per-mirror lock",
        $busy,
    );
    # a base-dir change moves the lock file itself, so it has to take the old lock or the
    # operation holding it becomes invisible to everything started afterwards
    pom_fails(
        "config mirror update --id test-mirror --base-dir '$base-moved'",
        "changing base-dir takes the per-mirror lock",
        $busy,
    );
    # a medium sync walks the mirror's whole link tree against one catalog of its pool, which a
    # snapshot creation adding files meanwhile would make it fail over
    my $medium_dir = "$testdir/lock-medium";
    mkdir($medium_dir) or die "mkdir $medium_dir: $!\n";
    pom_ok("config media add --id lock-medium --mirrors test-mirror"
        . " --mountpoint '$medium_dir' --sync false --verify-mode size");
    pom_fails("medium sync lock-medium", "a medium sync takes the per-mirror lock", $busy);
    pom_ok("config media remove --id lock-medium --remove-data true");

    # a dry run decides nothing and changes nothing, so it deliberately stays lock-free
    pom_ok("mirror snapshot prune test-mirror --keep-last 1 --dry-run");
    pass("a prune dry run still works while the lock is held");
    close($fh);

    # nothing above may have taken effect
    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/\Q$victim\E/, "the refused removal left the snapshot alone");
    unlike($out, qr/locked-out/, "the refused naming created no name");
    ok(-l "$mirror_dir/last", "the refused rename left the latest symlink alone");
    $out = pom_ok("config mirror list");
    like($out, qr/test-mirror/, "the refused mirror removal left the config entry alone");
    ok(-d $mirror_dir, "and left the mirror data alone");
    $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
    like($out, qr/"base-dir": "\Q$base\E"/, "the refused base-dir change was not saved");
};

subtest "a running creation holds the mirror lock" => sub {
    # The other lifecycle subtests take the lock from here, which cannot show that a creation
    # itself holds it while it runs. One stalled in its first request can.
    add_stalling_mirror('stall-mirror');
    my $creator = fork();
    die "fork: $!\n" unless defined $creator;
    if ($creator == 0) {
        open(STDOUT, '>', "$testdir/stall-create.log") or POSIX::_exit(1);
        open(STDERR, '>&', \*STDOUT) or POSIX::_exit(1);
        exec($pom_bin, 'mirror', 'snapshot', 'create', 'stall-mirror') or POSIX::_exit(127);
    }

    # Probe the lock without blocking until the creation holds it. Taking it here while it is
    # still free only makes the creation wait for a moment.
    my $held = 0;
    for (1 .. 500) {
        open(my $probe, '>>', "$testdir/stall-mirror/.stall-mirror.lck") or die "open: $!\n";
        my $free = flock($probe, 2 | 4);
        close($probe);
        if (!$free) {
            $held = 1;
            last;
        }
        Time::HiRes::sleep(0.02);
    }
    ok($held, "the creation took the mirror lock");
    for my $cmd (
        "mirror snapshot create stall-mirror",
        "mirror snapshot remove stall-mirror 2026-01-01T00:00:00Z",
    ) {
        pom_fails(
            $cmd,
            "'$cmd' is refused while it runs",
            qr/another snapshot operation is probably still running/,
        );
    }

    release_stalling_mirror('stall-mirror');
    waitpid($creator, 0);

    # A lock file that cannot be opened is a problem of its own, not a busy mirror.
    my $lock_file = "$testdir/stall-mirror/.stall-mirror.lck";
    unlink($lock_file) or die "unlink: $!\n";
    mkdir($lock_file) or die "mkdir: $!\n";
    my $lock_out = pom_fails(
        "mirror snapshot remove stall-mirror 2026-01-01T00:00:00Z",
        "a lock file that cannot be opened fails the operation",
        qr/cannot open lock file .* of mirror 'stall-mirror'/,
    );
    unlike($lock_out, qr/probably still running/, "without blaming another operation");
    rmdir($lock_file) or die "rmdir: $!\n";

    remove_stalling_mirror('stall-mirror');
};

subtest "config update rejects unusable latest-symlink changes" => sub {
    # Moving the symlink means reading it where it is now and writing it where it will be. When
    # base-dir moves in the same step those are two different directories, and which of them
    # holds the snapshots depends on whether the data was moved already.
    $out = pom_fails(
        "config mirror update --id test-mirror --base-dir '$base-elsewhere'"
            . " --latest-symlink-name moved",
        "changing base-dir and the symlink name together is refused",
        qr/cannot change base-dir and the latest-symlink settings in one update/,
    );
    $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
    like($out, qr/"base-dir": "\Q$base\E"/, "the rejected update changed nothing");

    # a name that cannot become a symlink has to be rejected before it is stored, otherwise it
    # would be saved and make every following snapshot creation fail
    mkdir("$mirror_dir/occupied") or die "mkdir: $!\n";
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink-name occupied",
        "a name occupied by a directory is refused",
        qr/'occupied' already exists in the mirror directory/,
    );
    $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
    like($out, qr/"latest-symlink-name": "last"/, "the unusable name was not stored");
    rmdir("$mirror_dir/occupied") or die "rmdir: $!\n";

    # So is one taken by a symlink: it is someone's snapshot name, or at least not ours, and
    # replacing it would take it away, or, if storing the configuration failed afterwards,
    # delete it for good.
    symlink('elsewhere', "$mirror_dir/taken") or die "symlink: $!\n";
    pom_fails(
        "config mirror update --id test-mirror --latest-symlink-name taken",
        "a name taken by a symlink is refused",
        qr/'taken' already exists in the mirror directory - .*'mirror snapshot unname'/,
    );
    is(readlink("$mirror_dir/taken"), 'elsewhere', "and the symlink is left alone");
    unlink("$mirror_dir/taken") or die "unlink: $!\n";

    # The symlink is moved before the configuration is stored, and moved back if storing fails.
    # A failure in either step would otherwise leave the old symlink behind under a name the
    # stored configuration no longer maintains, where nothing updates it any more.
    SKIP: {
        skip "root can write to read-only directories", 9 if $> == 0;
        my $last_target = readlink("$mirror_dir/last");

        chmod(0555, $mirror_dir) or die "chmod: $!\n";
        pom_fails(
            "config mirror update --id test-mirror --latest-symlink-name moved",
            "a symlink that cannot be moved fails the update",
        );
        chmod(0755, $mirror_dir) or die "chmod: $!\n";
        $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
        like($out, qr/"latest-symlink-name": "last"/, "without storing the new name");
        is(readlink("$mirror_dir/last"), $last_target, "and the symlink stays where it was");

        my $mode = (stat($testdir))[2] & 07777;
        chmod(0555, $testdir) or die "chmod: $!\n";
        pom_fails(
            "config mirror update --id test-mirror --latest-symlink-name moved",
            "a configuration that cannot be stored fails the update",
        );
        chmod($mode, $testdir) or die "chmod: $!\n";
        ok(!-e "$mirror_dir/moved", "the symlink was moved back");
        is(readlink("$mirror_dir/last"), $last_target, "to where it was");
        $out = pom_ok("config mirror show --id test-mirror --output-format json-pretty");
        like($out, qr/"latest-symlink-name": "last"/, "matching the stored configuration");
    }
};

subtest "create-all processes the mirrors in id order" => sub {
    # The configuration is a hash map, so without an imposed order the mirrors would be created,
    # and summarized, in a different order from run to run. Four mirrors, so that an unordered
    # run is next to impossible to pass three times by chance.
    for my $id (qw(aaa-mirror bbb-mirror zzz-mirror)) {
        pom_ok("config mirror add"
            . " --id $id"
            . " --repository '$repo'"
            . " --key-path '$key'"
            . " --architectures amd64"
            . " --base-dir '$testdir/$id'"
            . " --verify-mode size"
            . " --sync false");
    }
    my @ids = ('aaa-mirror', 'bbb-mirror', 'test-mirror', 'zzz-mirror');
    for (1 .. 3) {
        $out = pom_ok("mirror snapshot create-all --dry-run");
        my @created = $out =~ /^CREATING SNAPSHOT FOR '(\S+)'/mg;
        is_deeply(\@created, \@ids, "the mirrors are created in id order");
        my ($summary) = $out =~ /^SUMMARY:\n(.*)/ms;
        my @summarized = $summary =~ /^(\S+-mirror): OK$/mg;
        is_deeply(\@summarized, \@ids, "and summarized in that order");
    }
    pom_ok("config mirror remove --id $_ --remove-data true")
        for qw(aaa-mirror bbb-mirror zzz-mirror);
};

# no more snapshot creates needed, stop the HTTP server
stop_http_server();

subtest "snapshot pruning" => sub {
    # Derive the starting count instead of hard-coding it: the suite is a sequential pipeline, so
    # a hard-coded number silently couples this subtest to how many snapshots every earlier one
    # happens to leave behind.
    $out = pom_ok("mirror snapshot list test-mirror");
    my ($before) = $out =~ /(\d+) snapshots/;
    cmp_ok($before, '>=', 3, "several snapshots before pruning");

    # dry-run should not remove anything
    $out = pom_ok("mirror snapshot prune test-mirror --keep-last 1 --dry-run");
    like($out, qr/keep-last/, "dry-run shows keep reasons");

    my $data = pom_json("mirror snapshot prune test-mirror --keep-last 1 --dry-run");
    ok($data->{'dry-run'}, "JSON prune reports the dry run");
    is(
        scalar($data->{mirrors}->[0]->{snapshots}->@*),
        $before,
        "JSON prune decides on every snapshot",
    );
    ok($data->{removed} > 0, "JSON prune would remove something");
    my ($kept_entry) = grep { $_->{keep} } $data->{mirrors}->[0]->{snapshots}->@*;
    ok($kept_entry->{reason}, "kept entries carry a keep reason");

    $out = pom_ok("mirror snapshot list test-mirror");
    ($snap_count) = $out =~ /(\d+) snapshots/;
    is($snap_count, $before, "dry-run did not remove snapshots");

    # --keep-last 1 keeps the newest snapshot, and snap3 stays protected by its 'tagged' name,
    # so exactly those two survive no matter how many the earlier subtests left behind
    pom_ok("mirror snapshot prune test-mirror --keep-last 1");
    $out = pom_ok("mirror snapshot list test-mirror");
    ($snap_count) = $out =~ /(\d+) snapshots/;
    is($snap_count, 2, "prune kept keep-last plus named snapshot");
    like($out, qr/tagged/, "named snapshot survived pruning");
    unlike($out, qr/\Q$snap1\E/, "oldest unnamed snapshot was pruned");
};

subtest "prune keeps what the latest symlink serves" => sub {
    # After a creation that left the latest symlink alone, the snapshot it serves is no longer the
    # newest one. Pruning keeps it all the same: removing it would move the stable path, or take
    # it away, while the newer snapshot was kept off it on purpose.
    my $lbase = "$testdir/prune-latest";
    pom_ok("config mirror add"
        . " --id prune-latest"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$lbase'"
        . " --verify false"
        . " --sync false");
    my $ldir = "$lbase/prune-latest";
    my ($s1, $s2, $t) =
        ('2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', '2026-01-03T00:00:00Z');
    make_path("$ldir/$s1", "$ldir/$s2", "$ldir/$t");
    symlink($s2, "$ldir/last") or die "symlink: $!\n";

    $out = pom_ok("mirror snapshot prune prune-latest --keep-last 1 --dry-run");
    like($out, qr/^keep:\s+\Q$t\E \(keep-last\)$/m,
        "the newest snapshot is kept by the option");
    like($out, qr/^keep:\s+\Q$s2\E \(latest-symlink\)$/m, "the served one for the symlink");
    like($out, qr/^remove: \Q$s1\E$/m, "and the rest goes");

    pom_ok("mirror snapshot prune prune-latest --keep-last 1");
    ok(!-d "$ldir/$s1", "the unprotected snapshot is gone");
    ok(-d "$ldir/$s2", "the served one is still there");
    is(readlink("$ldir/last"), $s2, "and still served");

    # A symlink made by hand may use an absolute target for the same snapshot, which serves it
    # all the same, and so has to protect it all the same.
    unlink("$ldir/last") or die "unlink: $!\n";
    symlink(abs_path("$ldir/$s2"), "$ldir/last") or die "symlink: $!\n";
    $out = pom_ok("mirror snapshot prune prune-latest --keep-last 1 --dry-run");
    like($out, qr/^keep:\s+\Q$s2\E \(latest-symlink\)$/m,
        "an absolute target is protected too");

    pom_ok("config mirror remove --id prune-latest --remove-data true");
};

subtest "prune-all" => sub {
    # prune-all has its own per-mirror accounting and its own JSON document, separate from the
    # single-mirror command.
    my $data = pom_json("mirror snapshot prune-all --keep-last 1 --dry-run");
    ok($data->{'dry-run'}, "prune-all reports the dry run");
    ok((grep { $_->{id} eq 'test-mirror' } $data->{mirrors}->@*),
        "prune-all covers the mirror");
    ok(!exists $data->{gc}, "no gc document without --gc");
    is($data->{errors}, 0, "prune-all reports no errors");

    # with --gc the document must be present even though this run collects nothing, so a
    # consumer can tell "collected, nothing to do" from "never ran"
    $data = pom_json("mirror snapshot prune-all --keep-last 1 --gc");
    ok(exists $data->{gc}, "gc document present when --gc ran");
    is($data->{gc}->{errors}, 0, "gc reports its own error count");

    # The configuration is a hash map, so without an imposed order every all-mirrors command
    # would process the mirrors, and attribute a shared pool to one of them, differently from
    # run to run. A second mirror sorting first on the same pool pins the order.
    pom_ok("config mirror add"
        . " --id aaa-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$base'"
        . " --verify-mode size"
        . " --sync false");
    for (1 .. 3) {
        $out = pom_ok("mirror gc");
        my @order = $out =~ /^(\S+-mirror): /mg;
        is_deeply(\@order, ['aaa-mirror', 'test-mirror'], "mirrors are collected in id order");
        like(
            $out,
            qr/^test-mirror: base dir .* already GCed/m,
            "the shared pool is attributed to the first mirror by id",
        );
    }
    $data = pom_json("mirror snapshot prune-all --keep-last 1 --gc");
    is_deeply(
        [map { $_->{id} } $data->{mirrors}->@*],
        ['aaa-mirror', 'test-mirror'],
        "the prune-all document lists mirrors in id order",
    );
    is(
        $data->{gc}->{mirrors}->[0]->{id},
        'aaa-mirror',
        "and its collection is attributed the same way",
    );

    # The collection targets are deduplicated through a map of their own, so two mirrors on one
    # pool cannot show whether the collection is ordered too. Mirrors on pools of their own,
    # sorting between and after the existing ones.
    for my $id (qw(bbb-mirror zzz-mirror)) {
        pom_ok("config mirror add"
            . " --id $id"
            . " --repository '$repo'"
            . " --key-path '$key'"
            . " --architectures amd64"
            . " --base-dir '$testdir/$id'"
            . " --verify-mode size"
            . " --sync false");
    }
    for (1 .. 3) {
        $out = pom_ok("mirror snapshot prune-all --keep-last 1");
        is_deeply(
            [$out =~ /^Pruning '(\S+)'/mg],
            ['aaa-mirror', 'bbb-mirror', 'test-mirror', 'zzz-mirror'],
            "prune-all processes the mirrors in id order",
        );
        $out = pom_ok("mirror gc");
        is_deeply(
            [$out =~ /^(\S+-mirror): /mg],
            ['aaa-mirror', 'bbb-mirror', 'test-mirror', 'zzz-mirror'],
            "gc processes the mirrors in id order",
        );
        $data = pom_json("mirror snapshot prune-all --keep-last 1 --gc");
        is_deeply(
            [map { $_->{id} } $data->{gc}->{mirrors}->@*],
            ['aaa-mirror', 'bbb-mirror', 'zzz-mirror'],
            "the pools are collected in the id order of the mirrors attributed to them",
        );
    }
    pom_ok("config mirror remove --id $_ --remove-data true")
        for qw(aaa-mirror bbb-mirror zzz-mirror);
};

subtest "prune reports its work when garbage collection fails" => sub {
    # Snapshot removal happens before the collection, so a collection that fails afterwards
    # must not swallow the report. The caller needs to know which snapshots are already gone,
    # whatever the exit status ends up being.
    advance_time();
    my $snap_dir = "$mirror_dir/2026-02-02T02:02:02Z";
    mkdir($snap_dir) or die "mkdir $snap_dir: $!\n";

    # A pool file whose name is the right length but not hex makes the collection's pool scan
    # fail, while snapshot removal, which never reads the pool, still works.
    my $bogus = "$base/.pool/sha256/" . ('z' x 64);
    open(my $fh, '>', $bogus) or die "open $bogus: $!\n";
    close($fh);

    $out = pom_fails(
        "mirror snapshot prune test-mirror --keep-last 1 --gc",
        "a failed garbage collection fails the command",
        qr/garbage collection failed/,
    );
    like(
        $out,
        qr/^remove: \Q2026-02-02T02:02:02Z\E/m,
        "the report still lists what was removed",
    );
    ok(!-d $snap_dir, "and the snapshot really is gone");

    mkdir($snap_dir) or die "mkdir $snap_dir: $!\n";
    my $data = pom_json("mirror snapshot prune test-mirror --keep-last 1 --gc", noerr => 1);
    ok($data, "a JSON document is emitted even though the collection failed");
    is($data->{errors}, 0, "no snapshot removal failed");
    is($data->{gc}->{errors}, 1, "the collection failure is counted separately");
    ok(
        (grep { !$_->{keep} } $data->{mirrors}->[0]->{snapshots}->@*),
        "the removals are documented",
    );

    unlink($bogus) or die "unlink $bogus: $!\n";
    pom_ok("mirror gc test-mirror");
};

subtest "removal reports what it could not clean up" => sub {
    # Once the snapshot directory is gone, a failing cleanup step must not be reported as a
    # failed removal: the caller has to learn that the snapshot is gone and what was left
    # behind. A directory named like a snapshot with an impossible date makes the snapshot
    # listing fail, which the latest-symlink fixup runs into before the directory goes.
    my $cbase = "$testdir/cleanup";
    pom_ok("config mirror add"
        . " --id cleanup-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$cbase'"
        . " --verify-mode size"
        . " --sync false");
    my $cdir = "$cbase/cleanup-mirror";
    my ($older, $newer) = ('2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
    make_path("$cdir/$older", "$cdir/$newer", "$cdir/2026-99-99T99:99:99Z");
    symlink($newer, "$cdir/last") or die "symlink: $!\n";

    $out = pom_fails(
        "mirror snapshot remove cleanup-mirror $newer",
        "a failed cleanup step fails the command",
        qr/removed snapshot \Q$newer\E, but 1 cleanup step\(s\) failed/,
    );
    like($out, qr/failed to adjust 'last' symlink/, "the failed step is named");
    ok(!-d "$cdir/$newer", "the snapshot directory is gone regardless");

    make_path("$cdir/$newer");
    my $data = pom_json("mirror snapshot remove cleanup-mirror $newer", noerr => 1);
    is($data->{snapshot}, $newer, "the document names the removed snapshot");
    like($data->{'cleanup-errors'}->[0], qr/adjust 'last'/, "and lists the failed step");
    ok(!exists $data->{'latest-symlink'}, "without claiming a new symlink target");

    # A removal renames the snapshot to a hidden name before it deletes the files, so one that
    # cannot delete all of them still removes the snapshot, and leaves behind only files nothing
    # uses any more. Pruning has to count the snapshot as removed and report what is left.
    rmdir("$cdir/2026-99-99T99:99:99Z") or die "rmdir: $!\n";
    make_path("$cdir/$newer");
    my $hidden = "$cdir/.$older.removing";
    my $stuck = sub {
        make_path("$cdir/$older/dists");
        PVE::Tools::file_set_contents("$cdir/$older/dists/Release", "stuck\n");
        chmod(0555, "$cdir/$older/dists") or die "chmod: $!\n";
    };
    SKIP: {
        skip "root can unlink from a read-only directory", 19 if $> == 0;
        $stuck->();
        $data = pom_json("mirror snapshot prune cleanup-mirror --keep-last 1", noerr => 1);
        is($data->{removed}, 1, "a removal that cannot delete every file counts as done");
        is($data->{errors}, 1, "with one error");
        my ($entry) = grep { $_->{snapshot} eq $older } $data->{mirrors}->[0]->{snapshots}->@*;
        like(
            $entry->{'cleanup-errors'}->[0],
            qr/some files of the removed snapshot are left/,
            "with the reason on the snapshot",
        );
        ok(!-e "$cdir/$older", "the snapshot is gone");
        ok(-d $hidden, "its remaining files are left under a hidden name");
        unlike(pom_ok("mirror snapshot list cleanup-mirror"), qr/\Q$older\E/, "unlisted");

        # A leftover that cannot be deleted yet must not fail the collection of the others, and
        # neither may a directory next to the mirrors that cannot even be read.
        mkdir("$cbase/lost+found") or die "mkdir: $!\n";
        chmod(0, "$cbase/lost+found") or die "chmod: $!\n";
        $out = pom_ok("mirror gc cleanup-mirror");
        rmdir("$cbase/lost+found") or die "rmdir: $!\n";
        like($out, qr/Failed to remove .*\Q.$older.removing\E/, "the collection names it");
        chmod(0755, "$hidden/dists") or die "chmod: $!\n";
        $out = pom_ok("mirror gc cleanup-mirror");
        like($out, qr/Removing leftover .*\Q.$older.removing\E/, "and removes it once it can");
        ok(!-e $hidden, "for good");

        # The names and the latest symlink leave the snapshot before it goes, so that none of
        # them points at files being deleted.
        my $oldest = '2025-12-31T00:00:00Z';
        make_path("$cdir/$oldest");
        $stuck->();
        symlink($older, "$cdir/pinned") or die "symlink: $!\n";
        unlink("$cdir/last") or die "unlink: $!\n";
        symlink($older, "$cdir/last") or die "symlink: $!\n";
        $out = pom_fails(
            "mirror snapshot remove cleanup-mirror $older",
            "a removal leaving files behind fails",
            qr/removed snapshot \Q$older\E, but 1 cleanup step\(s\) failed/,
        );
        like(
            $out,
            qr/are left in .* for the next garbage collection/,
            "saying what becomes of them",
        );
        ok(!-e "$cdir/$older", "the snapshot is gone nonetheless");
        ok(!-l "$cdir/pinned", "its name was removed");
        is(
            readlink("$cdir/last"),
            $oldest,
            "and the latest symlink moved to the older snapshot",
        );

        # a leftover of an earlier removal of the same snapshot does not get in the way
        chmod(0755, "$hidden/dists") or die "chmod: $!\n";
        make_path("$cdir/$older");
        pom_ok("mirror snapshot remove cleanup-mirror $older");
        ok(!-e "$cdir/$older" && !-e $hidden, "a stale leftover goes along with the snapshot");

        # a snapshot that cannot even be renamed stays as it was, its names included
        make_path("$cdir/$older");
        symlink($older, "$cdir/pinned") or die "symlink: $!\n";
        chmod(0555, $cdir) or die "chmod: $!\n";
        pom_fails(
            "mirror snapshot remove cleanup-mirror $older",
            "a removal that cannot start fails",
        );
        chmod(0755, $cdir) or die "chmod: $!\n";
        ok(-d "$cdir/$older", "the snapshot is still there");
        is(readlink("$cdir/pinned"), $older, "and so is its name");
    }

    pom_ok("config mirror remove --id cleanup-mirror --remove-data true");
};

subtest "removal decides from the configuration read under the lock" => sub {
    # The lock file lives below the base directory, so the configuration entry has to be read
    # before the lock can be taken. A configuration update landing in between would leave the
    # removal classifying names against an entry that is already replaced: with the latest
    # symlink renamed meanwhile, it would delete the new name as if it were an ordinary pin.
    # The entry is read again under the lock, so the removal has to see the rename.
    my $rbase = "$testdir/reread";
    pom_ok("config mirror add"
        . " --id reread-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$rbase'"
        . " --verify false"
        . " --sync false");
    my $rdir = "$rbase/reread-mirror";
    my ($older, $newer) = ('2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
    make_path("$rdir/$older", "$rdir/$newer");
    # on the newer one, so that removing it has to re-point the symlink rather than leave it
    symlink($newer, "$rdir/last") or die "symlink: $!\n";

    open(my $lock, '>>', "$rbase/.reread-mirror.lck") or die "open lock: $!\n";
    flock($lock, 2) or die "flock: $!\n";

    # The child inherits the lock descriptor above, so a descriptor on the lock file only proves
    # something about the removal once the child has closed the inherited one. It reports that
    # through a pipe, and the polling below starts after the report: perl's close-on-exec alone
    # would leave the descriptor visible until the child gets around to exec.
    pipe(my $closed_r, my $closed_w) or die "pipe: $!\n";
    my $remover = fork();
    die "fork: $!\n" unless defined $remover;
    if ($remover == 0) {
        close($closed_r);
        close($lock) or POSIX::_exit(1);
        syswrite($closed_w, 'x') or POSIX::_exit(1);
        close($closed_w);
        open(STDOUT, '>', "$testdir/reread-remove.log") or POSIX::_exit(1);
        open(STDERR, '>&', \*STDOUT) or POSIX::_exit(1);
        exec($pom_bin, 'mirror', 'snapshot', 'remove', 'reread-mirror', $newer)
            or POSIX::_exit(127);
    }
    close($closed_w);
    my $closed = '';
    sysread($closed_r, $closed, 1);
    close($closed_r);
    is($closed, 'x', "the child closed the inherited lock descriptor");
    # Wait until the removal has the lock file open: the file's location comes from the entry,
    # so it has read the entry by then, and it cannot read it again before the lock is released
    # below. Observing that state rather than sleeping proves the removal decides from a second
    # read, not from a first one that merely happened to come late.
    my $lock_path = abs_path("$rbase/.reread-mirror.lck");
    my $waiting = 0;
    for (1 .. 1000) {
        if (grep { (readlink($_) // '') eq $lock_path } glob("/proc/$remover/fd/*")) {
            $waiting = 1;
            last;
        }
        Time::HiRes::sleep(0.01);
    }
    ok($waiting, "the removal has read the entry and waits for the lock");
    # Change the entry while it waits, directly in the file: the command for it would need the
    # very lock this test holds.
    my $cfg = PVE::Tools::file_get_contents($config);
    $cfg =~ s/^(mirror: reread-mirror\n)/$1\tlatest-symlink-name current\n/m
        or die "mirror entry not found in $config\n";
    PVE::Tools::file_set_contents($config, $cfg);
    rename("$rdir/last", "$rdir/current") or die "rename: $!\n";
    close($lock);

    waitpid($remover, 0);
    is($?, 0, "the removal completed once the lock was released");
    my $log = PVE::Tools::file_get_contents("$testdir/reread-remove.log");
    like(
        $log,
        qr/Updated 'current' symlink -> \Q$older\E/,
        "the removal re-pointed the renamed symlink instead of deleting it as a name",
    );
    is(
        readlink("$rdir/current") // 'MISSING',
        $older,
        "the stable path still serves a snapshot",
    );

    pom_ok("config mirror remove --id reread-mirror --remove-data true");
};

subtest "medium sync, status, diff and gc" => sub {
    my $medium_dir = "$testdir/medium";
    mkdir($medium_dir) or die "mkdir $medium_dir: $!\n";

    pom_ok("config media add"
        . " --id test-medium"
        . " --mirrors test-mirror"
        . " --mountpoint '$medium_dir'"
        . " --sync false"
        . " --verify-mode size");
    $out = pom_ok("config media list");
    like($out, qr/test-medium/, "medium listed");

    # The tree of an interrupted snapshot creation is part of no snapshot: a medium does not get
    # it, and a diff does not miss it there. Its files are links into the pool, like a real one's.
    my $stale = "$mirror_dir/2020-01-01T00:00:00Z.tmp";
    my ($source_release) = sort glob("$mirror_dir/*Z/dists/testing/Release");
    make_path("$stale/dists/testing");
    link($source_release, "$stale/dists/testing/Release") or die "link: $!\n";

    pom_ok("medium sync test-medium");
    ok(-f "$medium_dir/.mirror-state", "medium statefile written");
    ok(-d "$medium_dir/test-mirror", "mirror dir synced to medium");
    ok(
        !-e "$medium_dir/test-mirror/2020-01-01T00:00:00Z.tmp",
        "the tree of an interrupted snapshot creation is not synced",
    );
    my @medium_pools = glob("$medium_dir/.pool_*");
    ok(@medium_pools == 1, "medium has a pool for the mirror");

    $out = pom_ok("medium status test-medium");
    like($out, qr/Already synced mirrors:.*test-mirror/, "status shows synced mirror");
    my @counts = $out =~ /(\d+) snapshots?:/g;
    is(scalar(@counts), 2, "status lists the snapshots of source and medium");
    is($counts[0], $counts[1], "source and medium agree on the snapshot count");

    # a fully synced medium must show no differences in any category
    $out = pom_ok("medium diff test-medium");
    like($out, qr/^\t0 file\(s\) only on medium:/m, "diff shows no files only on medium");
    like($out, qr/^\t0 file\(s\) missing on medium:/m, "diff shows no files missing on medium");
    like(
        $out,
        qr/^\t0 file\(s\) diff between source and medium:/m,
        "diff shows no changed files",
    );

    # drop a file from the medium copy: diff must detect it and a re-sync restore it
    my ($victim) = sort glob("$medium_dir/test-mirror/*/dists/testing/Release");
    ok($victim, "found a synced Release copy on the medium");
    unlink($victim) or die "unlink $victim: $!\n";
    $out = pom_ok("medium diff test-medium");
    like($out, qr/^\t1 file\(s\) missing on medium:/m, "diff detects file missing on medium");

    # such a tree that an earlier sync copied goes, like a file that vanished from the source
    my $copied_tree = "$medium_dir/test-mirror/2020-01-01T00:00:00Z.tmp";
    my ($medium_inrelease) = sort glob("$medium_dir/test-mirror/*Z/dists/testing/InRelease");
    make_path("$copied_tree/dists/testing");
    link($medium_inrelease, "$copied_tree/dists/testing/InRelease") or die "link: $!\n";
    pom_ok("medium sync test-medium");
    ok(-s $victim, "re-sync restored the missing file");
    ok(!-e $copied_tree, "and removed the copied tree of an interrupted creation");
    File::Path::remove_tree($stale);

    # A damaged mirror file is caught while it is copied, unless the medium has verification
    # turned off, which copies it unchecked. Damaged in place and restored afterwards, as the
    # snapshots link the same inode.
    my $vdir = "$testdir/verify-medium";
    mkdir($vdir) or die "mkdir $vdir: $!\n";
    pom_ok("config media add"
        . " --id verify-medium"
        . " --mirrors test-mirror"
        . " --mountpoint '$vdir'"
        . " --sync false"
        . " --verify-mode size");
    my ($release) = sort glob("$base/test-mirror/*/dists/testing/Release");
    open(my $fh, '+<', $release) or die "open $release: $!\n";
    sysread($fh, my $byte, 1) or die "read: $!\n";
    sysseek($fh, 0, 0);
    syswrite($fh, chr(ord($byte) ^ 0xff)) or die "write: $!\n";
    pom_fails(
        "medium sync verify-medium",
        "a sync in size mode refuses a damaged mirror file",
        qr/SHA(256|512) mismatch/,
    );
    pom_ok("config media update --id verify-medium --verify-mode none");
    pom_ok("medium sync verify-medium");
    my $copy = $release =~ s{^\Q$base\E}{$vdir}r;
    open(my $copy_fh, '<', $copy) or die "open $copy: $!\n";
    sysread($copy_fh, my $copied, 1) or die "read: $!\n";
    close($copy_fh);
    is($copied, chr(ord($byte) ^ 0xff), "without verification it is copied unchecked");
    sysseek($fh, 0, 0);
    syswrite($fh, $byte) or die "write: $!\n";
    close($fh);
    pom_ok("config media remove --id verify-medium --remove-data true");

    pom_ok("medium gc test-medium");

    pom_ok("config media remove --id test-medium --remove-data true");
    ok(!-d $medium_dir, "medium data removed");
    $out = pom_ok("config media list");
    unlike($out, qr/test-medium/, "medium gone from config");
};

subtest "error handling" => sub {
    # server is down, snapshot create should fail
    pom_fails(
        "mirror snapshot create test-mirror",
        "snapshot create fails when server unreachable",
        qr/Neither Release\(\.gpg\) nor InRelease available/,
    );

    # nonexistent mirror ID
    pom_fails(
        "mirror snapshot list no-such-mirror",
        "nonexistent mirror ID fails",
        qr/no such mirror 'no-such-mirror'/,
    );

    # prune without any keep options
    pom_fails(
        "mirror snapshot prune test-mirror",
        "prune without keep options fails",
        qr/no prune options specified/,
    );
};

subtest "prune decides after taking the lifecycle lock" => sub {
    # Pruning must not read the snapshot list before it holds the lock. A removal finishing in
    # between would leave it deciding over a snapshot that is already gone: with --keep-last 1
    # it keeps the one that went and removes the last survivor, ending up with none.
    #
    # Built by hand on a mirror of its own: the decision only needs directories and a pool, and
    # an isolated mirror keeps the snapshot counts of the other subtests untouched.
    my $obase = "$testdir/prune-order";
    pom_ok("config mirror add"
        . " --id order-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --base-dir '$obase'"
        . " --verify-mode size"
        . " --sync false");
    my $odir = "$obase/order-mirror";
    make_path("$odir/2026-01-01T00:00:00Z", "$odir/2026-01-02T00:00:00Z");
    symlink('2026-01-02T00:00:00Z', "$odir/last") or die "symlink: $!\n";

    # Hold the exclusive pool lock in a child, so that the parked removal below keeps its
    # per-mirror lock until this side lets the child go. The child reports through a pipe once it
    # actually holds the lock and waits on a second one for the release, so every step below
    # waits for the state it needs rather than for a duration that happens to be long enough.
    pipe(my $ready_r, my $ready_w) or die "pipe: $!\n";
    pipe(my $release_r, my $release_w) or die "pipe: $!\n";
    my $holder = fork();
    die "fork: $!\n" unless defined $holder;
    if ($holder == 0) {
        close($ready_r);
        close($release_w);
        open(my $lock, '>>', "$obase/.pool/.lock") or POSIX::_exit(1);
        flock($lock, 2) or POSIX::_exit(1);
        syswrite($ready_w, 'x') or POSIX::_exit(1);
        sysread($release_r, my $release, 1);
        POSIX::_exit(0);
    }
    close($ready_w);
    close($release_r);
    my $signal = '';
    sysread($ready_r, $signal, 1);
    close($ready_r);
    is($signal, 'x', "the pool lock holder reported that it holds the lock");

    # Park the removal behind that pool lock, with the per-mirror lock already in its hands.
    # This fork shares the parent's descriptors, but perl sets close-on-exec, so the child has
    # to acquire both locks itself.
    my $remover = fork();
    die "fork: $!\n" unless defined $remover;
    if ($remover == 0) {
        open(STDOUT, '>', "$testdir/prune-order-remove.log") or POSIX::_exit(1);
        open(STDERR, '>&', \*STDOUT) or POSIX::_exit(1);
        exec($pom_bin, 'mirror', 'snapshot', 'remove', 'order-mirror', '2026-01-02T00:00:00Z')
            or POSIX::_exit(127);
    }

    # Probe the per-mirror lock until the removal owns it. Taking it here when it is still free
    # only costs the removal another attempt, and tells us it has not got there yet.
    my $parked = 0;
    for (1 .. 200) {
        open(my $probe, '>>', "$obase/.order-mirror.lck") or die "open probe: $!\n";
        if (flock($probe, 2 | 4)) {
            flock($probe, 8);
            close($probe);
            Time::HiRes::sleep(0.05);
        } else {
            close($probe);
            $parked = 1;
            last;
        }
    }
    ok($parked, "the parked removal holds the per-mirror lock");

    # The prune has to wait for that lock and only list the snapshots afterwards. Start it,
    # wait until it has the lock file open, and only then let the removal finish: the two are
    # known to overlap that way, however long either takes to start.
    my $pruner = fork();
    die "fork: $!\n" unless defined $pruner;
    if ($pruner == 0) {
        open(STDOUT, '>', "$testdir/prune-order-prune.log") or POSIX::_exit(1);
        open(STDERR, '>&', \*STDOUT) or POSIX::_exit(1);
        exec($pom_bin, 'mirror', 'snapshot', 'prune', 'order-mirror', '--keep-last', '1')
            or POSIX::_exit(127);
    }
    my $lock_path = abs_path("$obase/.order-mirror.lck");
    my $waiting = 0;
    for (1 .. 1000) {
        if (grep { (readlink($_) // '') eq $lock_path } glob("/proc/$pruner/fd/*")) {
            $waiting = 1;
            last;
        }
        Time::HiRes::sleep(0.01);
    }
    ok($waiting, "the prune waits for the per-mirror lock");
    syswrite($release_w, 'x') or die "write: $!\n";
    close($release_w);

    waitpid($pruner, 0);
    my $prune_rc = $?;
    waitpid($remover, 0);
    my $remove_rc = $?;
    waitpid($holder, 0);
    my $holder_rc = $?;
    my $prune_out = PVE::Tools::file_get_contents("$testdir/prune-order-prune.log");

    is($holder_rc, 0, "the pool lock holder exited cleanly");
    is($remove_rc, 0, "the parked removal completed");
    is($prune_rc, 0, "the prune got the lock and ran, rather than timing out");

    unlike(
        $prune_out,
        qr/2026-01-02T00:00:00Z/,
        "the prune decision does not mention the removed snapshot",
    );
    like(
        $prune_out,
        qr/keep:\s+2026-01-01T00:00:00Z/,
        "it decided over the snapshot that actually survived",
    );
    my @left = grep { !-l $_ } glob("$odir/*");
    is(scalar(@left), 1, "--keep-last 1 left exactly one snapshot");
    is(
        readlink("$odir/last") // 'MISSING',
        '2026-01-01T00:00:00Z',
        "the latest symlink points at the survivor",
    );

    pom_ok("config mirror remove --id order-mirror --remove-data true");
};

subtest "mirror removal" => sub {
    # Without --remove-data, a mirror whose base directory is not writable, where no snapshot
    # operation can run and no lock file can be created, is dropped from the configuration all
    # the same, as it always was.
    SKIP: {
        skip "root can write to read-only directories", 3 if $> == 0;
        my $rbase = "$testdir/readonly";
        pom_ok("config mirror add"
            . " --id readonly-mirror"
            . " --repository '$repo'"
            . " --key-path '$key'"
            . " --architectures amd64"
            . " --base-dir '$rbase'"
            . " --verify false"
            . " --sync false");
        unlink("$rbase/.readonly-mirror.lck");
        chmod(0555, $rbase) or die "chmod: $!\n";
        # the same goes for updating its entry, the lifecycle fields included
        pom_ok("config mirror update --id readonly-mirror --latest-symlink false");
        pom_ok("config mirror update --id readonly-mirror --base-dir '$rbase-moved'");
        like(
            pom_ok("config mirror show --id readonly-mirror --output-format json-pretty"),
            qr/"base-dir": "\Q$rbase-moved\E"/,
            "a read-only mirror can be updated",
        );
        pom_ok("config mirror update --id readonly-mirror --base-dir '$rbase'");
        pom_ok("config mirror remove --id readonly-mirror --remove-data false");
        chmod(0755, $rbase) or die "chmod: $!\n";
        unlike(
            pom_ok("config mirror list"),
            qr/readonly-mirror/,
            "a read-only mirror is removed",
        );
        ok(-d "$rbase/readonly-mirror", "without its data");
    }

    pom_ok("config mirror remove --id test-mirror --remove-data true");
    my (undef, $list_out) = pom("config mirror list", noerr => 1);
    unlike($list_out, qr/test-mirror/, "mirror removed from config");
};

done_testing();
