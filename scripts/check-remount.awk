# Ответы ядра, без эха команд. Оба чтения должны относиться к своему mount.
{ sub(/\r$/, "") }
/^  Mounting fat32 at \/mnt from disk sdb\.\.\. OK \(fat32, ro\)$/ {
    if (stage == 0 || stage == 4) stage++
    next
}
/^hello from fat32$/ { if (stage == 1 || stage == 5) stage++; next }
/^sync: done$/ { if (stage == 2) stage++; next }
/^Unmounted \/mnt$/ { if (stage == 3) stage++; next }
END { exit (stage != 6) }
