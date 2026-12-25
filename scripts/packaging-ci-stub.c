/* Minimal ELF stand-in for packaging CI until a release binary is wired in.
 *
 * The RPM %install/%check steps and packaging/debian/build-deb.sh execute the
 * staged binary (--generate-man, --help). The glibc floor check also requires
 * a dynamically linked ELF with versioned GLIBC symbols, so a shell stub
 * cannot be used. Compile this on Rocky Linux 9 / RHEL 9 (glibc 2.34).
 */
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv)
{
    if (argc >= 2 && strcmp(argv[1], "--generate-man") == 0) {
        fputs(".TH CADUCEUS 1\n.SH NAME\ncaduceus \\- packaging CI stub\n", stdout);
        return 0;
    }
    fputs("caduceus packaging CI stub\n", stdout);
    return 0;
}
