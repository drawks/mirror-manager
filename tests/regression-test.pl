#!/usr/bin/perl
#
# Regression test suite for proxmox-offline-mirror.
#
# Requires: setup-test-repo.pl in the same directory, a built binary.
# Requires: faketime, python3 (http.server), sq, timeout (coreutils)
#
# Usage: regression-test.pl [path-to-binary]

use v5.36;

use Cwd qw(abs_path);
use File::Basename qw(dirname);
use File::Temp qw(tempdir);
use Test::More;

use PVE::Tools qw(run_command);

my $script_dir = dirname(abs_path($0));
my $pom_bin = $ARGV[0] // "$script_dir/../target/debug/proxmox-offline-mirror";

die "ERROR: binary not found at $pom_bin - build first with 'cargo build'\n"
    unless -x $pom_bin;

for my $cmd (qw(faketime python3 sq timeout)) {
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

# Assert a command fails. Optionally pin WHY: a bare exit-code check also passes when the
# binary crashes, times out, or fails for a completely unrelated reason, which matters most for
# the assertions guarding signature verification.
sub pom_fails($args, $desc, $expect = undef) {
    my ($rc, $out) = pom($args, noerr => 1);
    cmp_ok($rc, '>', 0, $desc);
    like($out, $expect, "$desc - for the expected reason") if $expect;
    return $out;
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
my $mirror_dir = "$base/test-mirror";

$ENV{PROXMOX_OFFLINE_MIRROR_CONFIG} = $config;

# Shared state across subtests (sequential pipeline).
my ($out, $snap1, $snap2, $snap3, $snap_count);

subtest "config management" => sub {
    pom_ok("config mirror add"
        . " --id test-mirror"
        . " --repository '$repo'"
        . " --key-path '$key'"
        . " --architectures amd64"
        . " --architectures all"
        . " --base-dir '$base'"
        . " --verify true"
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

subtest "snapshot creation" => sub {
    $out = pom_ok("mirror snapshot create test-mirror");
    like($out, qr/Rotating temp\. snapshot/, "snapshot created");

    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/1 snapshot\b/, "snapshot listed");
    ($snap1) = $out =~ /^- (\S+)/m;
    like($snap1 // '', qr/T/, "snapshot has timestamp format");

    ok(-d "$mirror_dir/$snap1", "snapshot dir exists");
    ok(-f "$mirror_dir/$snap1/dists/testing/Release", "release file exists");
    ok(-d "$base/.pool", "pool dir exists");
};

subtest "second snapshot + re-use" => sub {
    advance_time();

    $out = pom_ok("mirror snapshot create test-mirror");
    like($out, qr/Rotating temp\. snapshot/, "second snapshot created");

    $out = pom_ok("mirror snapshot list test-mirror");
    like($out, qr/2 snapshots/, "two snapshots listed");
    my @snaps = $out =~ /^- (\S+)/mg;
    $snap2 = $snaps[-1];

    # the unchanged Release file must be hardlink-shared (same inode) across both snapshots,
    # proving the pool re-used it rather than re-fetching and storing a second copy
    my $ino1 = (stat("$mirror_dir/$snap1/dists/testing/Release"))[1];
    my $ino2 = (stat("$mirror_dir/$snap2/dists/testing/Release"))[1];
    ok($ino1 && $ino2, "Release files present in both snapshots");
    is($ino2, $ino1, "unchanged Release is hardlink-shared between snapshots (pool re-use)");
};

subtest "snapshot diff" => sub {
    # snap1 and snap2 mirror the same unchanged repo, so the diff must be empty in all three
    # categories - a vacuous "the word file(s) appeared" check would pass even on a broken diff
    $out = pom_ok("mirror snapshot diff test-mirror '$snap1' '$snap2'");
    like($out, qr/added 0 file/, "no files added between identical snapshots");
    like($out, qr/removed 0 file/, "no files removed between identical snapshots");
    like($out, qr/ 0 file\(s\) diff/, "no files changed between identical snapshots");
};

subtest "snapshot removal" => sub {
    pom_ok("mirror snapshot remove test-mirror '$snap2'");

    $out = pom_ok("mirror snapshot list test-mirror");
    unlike($out, qr/\Q$snap2\E/, "removed snapshot gone from list");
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
    like(pom_ok("config mirror list"), qr/linkdir-mirror/, "an empty link directory is taken over");
    pom_ok("config mirror remove --id linkdir-mirror --remove-data true");
};

subtest "dry run" => sub {
    $out = pom_ok("mirror snapshot create test-mirror --dry-run");
    unlike($out, qr/Rotating temp\. snapshot/, "dry run does not rotate");

    $out = pom_ok("mirror snapshot list test-mirror");
    # the heading is singular for a single snapshot, so match either form
    ($snap_count) = $out =~ /(\d+) snapshots?/;
    is($snap_count, 1, "dry run did not create snapshot");
};

# no more snapshot creates needed, stop the HTTP server
stop_http_server();

subtest "medium sync, status, diff and gc" => sub {
    my $medium_dir = "$testdir/medium";
    mkdir($medium_dir) or die "mkdir $medium_dir: $!\n";

    pom_ok("config media add"
        . " --id test-medium"
        . " --mirrors test-mirror"
        . " --mountpoint '$medium_dir'"
        . " --sync false"
        . " --verify false");
    $out = pom_ok("config media list");
    like($out, qr/test-medium/, "medium listed");

    pom_ok("medium sync test-medium");
    ok(-f "$medium_dir/.mirror-state", "medium statefile written");
    ok(-d "$medium_dir/test-mirror", "mirror dir synced to medium");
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
    like($out, qr/^\t0 file\(s\) diff between source and medium:/m, "diff shows no changed files");

    # drop a file from the medium copy: diff must detect it and a re-sync restore it
    my ($victim) = sort glob("$medium_dir/test-mirror/*/dists/testing/Release");
    ok($victim, "found a synced Release copy on the medium");
    unlink($victim) or die "unlink $victim: $!\n";
    $out = pom_ok("medium diff test-medium");
    like($out, qr/^\t1 file\(s\) missing on medium:/m, "diff detects file missing on medium");

    pom_ok("medium sync test-medium");
    ok(-s $victim, "re-sync restored the missing file");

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
        "mirror snapshot list no-such-mirror", "nonexistent mirror ID fails",
        qr/no such mirror 'no-such-mirror'/,
    );
};

subtest "mirror removal" => sub {
    pom_ok("config mirror remove --id test-mirror --remove-data true");
    my (undef, $list_out) = pom("config mirror list", noerr => 1);
    unlike($list_out, qr/test-mirror/, "mirror removed from config");
};

done_testing();
