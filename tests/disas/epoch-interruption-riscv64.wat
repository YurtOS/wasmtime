;;! target = "riscv64gc-unknown-linux-gnu"
;;! test = "compile"
;;! flags = ["-Wepoch-interruption=y"]

(module (func (loop (br 0))))
;; wasm[0]::function[0]:
;;       addi    sp, sp, -0x10
;;       sd      ra, 8(sp)
;;       sd      s0, 0(sp)
;;       mv      s0, sp
;;       ld      t6, 8(a0)
;;       ld      t6, 0x18(t6)
;;       addi    t6, t6, 0x30
;;       bgeu    sp, t6, 8
;;       .byte   0x00, 0x00, 0x00, 0x00
;;       addi    sp, sp, -0x20
;;       sd      s2, 0x18(sp)
;;       sd      s3, 0x10(sp)
;;       sd      s4, 8(sp)
;;       ld      s2, 0x18(a0)
;;       ld      a2, 0(s2)
;;       ld      s3, 8(a0)
;;       mv      s4, a0
;;       ld      a0, 8(s3)
;;       bgeu    a2, a0, 0x10
;;       ld      a1, 0(s2)
;;       bgeu    a1, a0, 0x18
;;       j       -8
;;       mv      a0, s4
;;       auipc   ra, 0
;;       jalr    ra, ra, 0xa0
;;       j       -0x18
;;       ld      a0, 8(s3)
;;       bltu    a1, a0, -0x20
;;       mv      a0, s4
;;       auipc   ra, 0
;;       jalr    ra, ra, 0x88
;;       j       -0x30
