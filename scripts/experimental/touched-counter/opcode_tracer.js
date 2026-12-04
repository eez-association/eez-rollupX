{
  // Opcodes whose value the block's builder/proposer chooses, keyed by opcode number.
  // BLOCKHASH, NUMBER, TIMESTAMP, BASEFEE and BLOBBASEFEE are predictable and not recorded.
  ops: {65: "COINBASE", 68: "PREVRANDAO", 69: "GASLIMIT"},
  // Code address of each open sub-call frame (differs from the context under DELEGATECALL).
  codes: [],
  hits: {},
  enter: function (frame) { this.codes.push(toHex(frame.getTo())); },
  exit: function (res) { this.codes.pop(); },
  step: function (log, db) {
    var name = this.ops[log.op.toNumber()];
    if (name === undefined) return;
    var ctx = toHex(log.contract.getAddress());
    var code = this.codes.length > 0 ? this.codes[this.codes.length - 1] : ctx;
    var key = name + "|" + ctx + "|" + code;
    this.hits[key] = (this.hits[key] || 0) + 1;
  },
  fault: function (log, db) {},
  result: function (ctx, db) {
    var out = [];
    for (var k in this.hits) {
      var p = k.split("|");
      out.push({op: p[0], context: p[1], code: p[2], count: this.hits[k]});
    }
    return {hits: out, error: ctx.error ? String(ctx.error) : null};
  }
}
