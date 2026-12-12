import RethTrieSparse.Spec.AbstractRoot
import RethTrieSparse.Spec.Encoding

/-! # The root's encoding is a hash

With 64-nibble keys, as in a secured trie whose keys are Keccak-256 hashes, the RLP of a
non-empty canonical trie is at least 33 bytes long, so its reference is 0xa0 followed by the hash
of the RLP. This is what makes the expect on as_hash() in root() unreachable. -/

namespace reth_trie_sparse.abstract

open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

/-! ## Sizes of encodings -/

theorem size_hp_eq (x : List Nibble) (isLeaf : Bool) :
    (nibbleListToCompact x isLeaf).size = x.length / 2 + 1 := by
  unfold nibbleListToCompact
  split
  · simp [ByteArray.size, spec.length_packNibbles']
    omega
  · simp [ByteArray.size, spec.length_packNibbles']
    omega

theorem lengthPrefix_size {k : PayloadKind} {n : Nat} {p : ByteArray} (h : lengthPrefix k n = .ok p) :
    1 ≤ p.size := by
  unfold lengthPrefix at h
  split at h
  · cases h; simp [ByteArray.size]
  · split at h
    · cases h; rw [ByteArray.size_append]; exact Nat.le_add_right_of_le (le_of_eq rfl)
    · cases h

theorem listEnc_size {p e : ByteArray} (h : listEnc p = .ok e) : p.size + 1 ≤ e.size := by
  unfold listEnc at h
  cases hp : lengthPrefix .list p.size with
  | error _ => simp [hp, bind, Except.bind] at h
  | ok q =>
    simp only [hp, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
    subst h
    have := lengthPrefix_size hp
    simp only [ByteArray.size_append]
    omega

theorem encodeBytes_size {d e : ByteArray} (h : encodeBytes d = .ok e) : d.size ≤ e.size := by
  unfold encodeBytes at h
  split at h
  · cases h; exact le_refl _
  · cases hp : lengthPrefix .bytes d.size with
    | error _ => simp [hp, bind, Except.bind] at h
    | ok q =>
      simp only [hp, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
      subst h
      simp only [ByteArray.size_append]
      omega

theorem refOf_size (e : ByteArray) : min e.size 32 ≤ (refOf e).size := by
  unfold refOf
  split
  · omega
  · have h32 : (⟨(keccak e).toArray⟩ : ByteArray).size = 32 := by simp [ByteArray.size]
    rw [ByteArray.size_append, h32]
    have : (⟨#[0xa0]⟩ : ByteArray).size = 1 := rfl
    omega

/-! ## Key lengths -/

/-- Every key under t has n nibbles. -/
def KeysLen (n : Nat) (t : ATrie) : Prop := ∀ e ∈ t.entries, e.1.length = n

theorem mem_entriesFrom_of_mem : ∀ (cs : List ATrie) (i : Nat) {c : ATrie} {e : List Nibble × ByteArray},
    c ∈ cs → e ∈ c.entries → ∃ x : Nibble, (x :: e.1, e.2) ∈ entriesFrom i cs
  | [], _, _, _, hc, _ => by cases hc
  | c' :: cs, i, c, e, hc, he => by
    simp only [entriesFrom, List.mem_append]
    rcases List.mem_cons.mp hc with rfl | hc
    · exact ⟨Fin.ofNat 16 i, Or.inl (List.mem_map.mpr ⟨e, he, rfl⟩)⟩
    · obtain ⟨x, hx⟩ := mem_entriesFrom_of_mem cs (i + 1) hc he
      exact ⟨x, Or.inr hx⟩

theorem refsOf_ok : ∀ (cs : List ATrie) {r : ByteArray}, refsOf cs = .ok r → ∀ c ∈ cs, ∃ x, c.ref = .ok x
  | [], _, _, c, hc => by cases hc
  | c' :: cs, r, h, c, hc => by
    rw [refsOf] at h
    cases h1 : c'.ref with
    | error _ => simp [h1, bind, Except.bind] at h
    | ok a =>
      cases h2 : refsOf cs with
      | error _ => simp [h1, h2, bind, Except.bind] at h
      | ok b =>
        rcases List.mem_cons.mp hc with rfl | hc
        · exact ⟨a, h1⟩
        · exact refsOf_ok cs h2 c hc

theorem refsOf_size_length : ∀ (cs : List ATrie) {r : ByteArray}, refsOf cs = .ok r →
    (∀ c ∈ cs, ∀ x, c.ref = .ok x → 1 ≤ x.size) → cs.length ≤ r.size
  | [], _, _, _ => by simp
  | c' :: cs, r, h, hpos => by
    rw [refsOf] at h
    cases h1 : c'.ref with
    | error _ => simp [h1, bind, Except.bind] at h
    | ok a =>
      cases h2 : refsOf cs with
      | error _ => simp [h1, h2, bind, Except.bind] at h
      | ok b =>
        simp only [h1, h2, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
        subst h
        have ha := hpos c' (List.mem_cons_self) a h1
        have hb := refsOf_size_length cs h2 (fun c hc x hx => hpos c (List.mem_cons_of_mem _ hc) x hx)
        simp only [List.length_cons, ByteArray.size_append]
        omega

theorem refsOf_size : ∀ (cs : List ATrie) {r : ByteArray}, refsOf cs = .ok r →
    (∀ c ∈ cs, ∀ x, c.ref = .ok x → 1 ≤ x.size) →
    ∀ c0 ∈ cs, ∀ x0, c0.ref = .ok x0 → cs.length - 1 + x0.size ≤ r.size
  | [], _, _, _, c0, hc0, _, _ => by cases hc0
  | c' :: cs, r, h, hpos, c0, hc0, x0, hx0 => by
    rw [refsOf] at h
    cases h1 : c'.ref with
    | error _ => simp [h1, bind, Except.bind] at h
    | ok a =>
      cases h2 : refsOf cs with
      | error _ => simp [h1, h2, bind, Except.bind] at h
      | ok b =>
        simp only [h1, h2, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
        subst h
        have hpos' : ∀ c ∈ cs, ∀ x, c.ref = .ok x → 1 ≤ x.size :=
          fun c hc x hx => hpos c (List.mem_cons_of_mem _ hc) x hx
        have hb := refsOf_size_length cs h2 hpos'
        have ha := hpos c' (List.mem_cons_self) a h1
        simp only [List.length_cons, ByteArray.size_append]
        rcases List.mem_cons.mp hc0 with rfl | hc0
        · rw [h1] at hx0; cases hx0; omega
        · have := refsOf_size cs h2 hpos' c0 hc0 x0 hx0
          have hl : 1 ≤ cs.length := List.length_pos_of_mem hc0
          omega

/-! ## The bound -/

/-- A canonical trie whose keys all have n ≤ 64 nibbles encodes to at least n / 2 + 1 bytes. -/
theorem enc_size_of_keys {t : ATrie} (ht : Canonical t) :
    ∀ {n : Nat}, n ≤ 64 → KeysLen n t → ∀ {e : ByteArray}, t.enc = .ok e → n / 2 + 1 ≤ e.size := by
  induction ht with
  | @leaf k v hv =>
    intro n hn hk e he
    have hkl : k.length = n := hk (k, v) (by simp [ATrie.entries])
    rw [ATrie.enc, leafEnc, encode_list_eq, joinEncodings_two] at he
    cases h1 : encode (.bytes (nibbleListToCompact k true)) with
    | error _ => simp [h1, bind, Except.bind] at he
    | ok x =>
      cases h2 : encode (.bytes v) with
      | error _ => simp [h1, h2, bind, Except.bind] at he
      | ok y =>
        simp only [h1, h2, bind, Except.bind, pure, Except.pure] at he
        have hx := encodeBytes_size (by rw [← encode_bytes_eq]; exact h1)
        have hl := listEnc_size he
        rw [size_hp_eq, hkl] at hx
        simp only [ByteArray.size_append] at hl
        omega
  | @ext k c hk0 hcb hc ih =>
    intro n hn hk e he
    obtain ⟨e0, he0⟩ := List.exists_mem_of_ne_nil _ (Canonical.entries_ne_nil hc)
    have hlen0 := hk (k ++ e0.1, e0.2) (by rw [entries_ext]; exact List.mem_map.mpr ⟨e0, he0, rfl⟩)
    simp only [List.length_append] at hlen0
    have hkc : KeysLen (n - k.length) c := fun e' he' => by
      have := hk (k ++ e'.1, e'.2) (by rw [entries_ext]; exact List.mem_map.mpr ⟨e', he', rfl⟩)
      simp only [List.length_append] at this
      omega
    rw [ATrie.enc, ref_eq_of_canonical hc] at he
    cases hce : c.enc with
    | error _ => simp [hce, bind, Except.bind, Functor.map, Except.map] at he
    | ok ec =>
      have hic := ih (by omega) hkc hce
      simp only [hce, Functor.map, Except.map, bind, Except.bind, extEnc] at he
      cases hp : encodeBytes (nibbleListToCompact k false) with
      | error _ => simp [hp] at he
      | ok p =>
        simp only [hp] at he
        have hps := encodeBytes_size hp
        rw [size_hp_eq] at hps
        have hl := listEnc_size he
        have hr := refOf_size ec
        simp only [ByteArray.size_append] at hl
        omega
  | @branch cs hlen h2 hcs ih =>
    intro n hn hk e he
    obtain ⟨c0, hc0, hp0⟩ : ∃ c0 ∈ cs, (c0 matches .leaf .. | .ext .. | .branch ..) = true := by
      obtain ⟨c0, hc0⟩ := List.exists_mem_of_length_pos (lt_of_lt_of_le (by decide : 0 < 2) h2)
      exact ⟨c0, (List.mem_filter.mp hc0).1, (List.mem_filter.mp hc0).2⟩
    have hne0 : c0 ≠ .empty := by rintro rfl; simp at hp0
    have hcan0 := hcs c0 hc0 hne0
    obtain ⟨e0, he0⟩ := List.exists_mem_of_ne_nil _ (Canonical.entries_ne_nil hcan0)
    obtain ⟨x, hx⟩ := mem_entriesFrom_of_mem cs 0 hc0 he0
    have hn1 := hk _ (by rw [entries_branch]; exact hx)
    simp only [List.length_cons] at hn1
    have hkc : ∀ c ∈ cs, KeysLen (n - 1) c := fun c hc e' he' => by
      obtain ⟨y, hy⟩ := mem_entriesFrom_of_mem cs 0 hc he'
      have := hk _ (by rw [entries_branch]; exact hy)
      simp only [List.length_cons] at this
      omega
    have hEncSize : ∀ c ∈ cs, c ≠ .empty → ∀ ec, c.enc = .ok ec → (n - 1) / 2 + 1 ≤ ec.size :=
      fun c hc hne ec hec => ih c hc hne (by omega) (hkc c hc) hec
    have hpos : ∀ c ∈ cs, ∀ x, c.ref = .ok x → 1 ≤ x.size := by
      intro c hc x hx
      by_cases hce : c = .empty
      · subst hce; rw [ATrie.ref] at hx; cases hx; simp [ByteArray.size]
      · rw [ref_eq_of_canonical (hcs c hc hce)] at hx
        cases hec : c.enc with
        | error _ => simp [hec, Functor.map, Except.map] at hx
        | ok ec =>
          simp only [hec, Functor.map, Except.map, Except.ok.injEq] at hx
          subst hx
          have := hEncSize c hc hce ec hec
          have := refOf_size ec
          omega
    rw [ATrie.enc] at he
    cases hr : refsOf cs with
    | error _ => simp [hr, bind, Except.bind] at he
    | ok r =>
      simp only [hr, bind, Except.bind, branchEnc] at he
      obtain ⟨x0, hx0⟩ := refsOf_ok cs hr c0 hc0
      have hx0' := hx0
      rw [ref_eq_of_canonical hcan0] at hx0'
      cases hec : c0.enc with
      | error _ => simp [hec, Functor.map, Except.map] at hx0'
      | ok ec =>
        simp only [hec, Functor.map, Except.map, Except.ok.injEq] at hx0'
        have h0 := hEncSize c0 hc0 hne0 ec hec
        have hrs := refOf_size ec
        rw [hx0'] at hrs
        have hsz := refsOf_size cs hr hpos c0 hc0 x0 hx0
        have hl := listEnc_size he
        simp only [ByteArray.size_append, hlen] at hl hsz
        have : (⟨#[0x80]⟩ : ByteArray).size = 1 := rfl
        omega

/-- With 64-nibble keys, the RLP of a non-empty canonical trie is at least 33 bytes. -/
theorem root_enc_size {t : ATrie} (ht : Canonical t) (hk : KeysLen 64 t) {e : ByteArray} (he : t.enc = .ok e) :
    33 ≤ e.size := by
  have := enc_size_of_keys ht (le_refl 64) hk he
  omega

theorem mapM_ok_mem {α β ε : Type} {f : α → Except ε β} {P : β → Prop} (hf : ∀ a b, f a = .ok b → P b) :
    ∀ (l : List α) (obj : List β), l.mapM f = .ok obj → ∀ b ∈ obj, P b
  | [], obj, h => by
    simp only [List.mapM_nil, pure, Except.pure, Except.ok.injEq] at h
    subst h; simp
  | a :: l, obj, h => by
    rw [List.mapM_cons] at h
    cases ha : f a with
    | error _ => simp [ha, bind, Except.bind] at h
    | ok b =>
      cases hl : l.mapM f with
      | error _ => simp [ha, hl, bind, Except.bind] at h
      | ok rest =>
        simp only [ha, hl, bind, Except.bind, pure, Except.pure, Except.ok.injEq] at h
        subst h
        intro b' hb'
        rcases List.mem_cons.mp hb' with rfl | hb'
        · exact hf a b' ha
        · exact mapM_ok_mem hf l rest hl b' hb'

/-- In a secured trie, every key is the 64 nibbles of a Keccak-256 hash. -/
theorem keys_of_secured {data : List (ByteArray × ByteArray)} {obj : List (List Nibble × ByteArray)}
    (h : prepareData keccak data true = .ok obj) : ∀ e ∈ obj, e.1.length = 64 := by
  rw [prepareData_eq] at h
  refine mapM_ok_mem (fun a b hab => ?_) data obj h
  obtain ⟨k, v⟩ := a
  simp only at hab
  split at hab
  · cases hab
  · simp only [Except.ok.injEq] at hab
    subst hab
    simp only [keyPath_eq, ite_true, length_bytesToNibbleList]
    simp [ByteArray.size]

end reth_trie_sparse.abstract
