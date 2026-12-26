import RethTrieSparse.Spec.UpdApply

/-! # Compute the applied subsequence from the proof requests -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Requests added to the existing queue, in input order. Each deferred key
encountered an edge that was already hidden at the start of the batch. -/
structure Requests (a : Arena) (root : Idx) (P0 : Path) (us : List UEntry) (rs : List Ticket) : Prop where
  ordered : rs.Pairwise fun x y => x.1.val < y.1.val
  addresses : ∀ r ∈ rs, ∃ x, us[r.1.val]? = some x ∧ Waiting a root P0 x.2.1.nibbles x.1 r.2

/-- Ignore exactly those updates whose zero-based indices were returned in the
new part of the request queue. In particular, duplicate keys are not coalesced. -/
def accepted (us : List UEntry) (rs : List Ticket) : List UEntry :=
  (us.zipIdx.filter fun x => decide (x.2 ∉ rs.map (fun r => r.1.val))).map Prod.fst

theorem accepted_all (us : List UEntry) : accepted us [] = us := by
  simp [accepted, List.zipIdx_map_fst]

theorem Requests.nil (a i p us) : Requests a i p us [] :=
  ⟨by simp, by simp⟩

theorem Requests.bound {a i p us rs} (h : Requests a i p us rs) (r) (hr : r ∈ rs) :
    r.1.val < us.length := by
  obtain ⟨_, he, -⟩ := h.addresses _ hr
  exact (List.getElem?_eq_some_iff.mp he).1

theorem Requests.commit {a i p us rs} (h : Requests a i p us rs) (x : UEntry) :
    Requests a i p (us ++ [x]) rs ∧ accepted (us ++ [x]) rs = accepted us rs ++ [x] := by
  refine ⟨⟨h.ordered, ?_⟩, ?_⟩
  · intro r hr; rw [List.getElem?_append_left (h.bound r hr)]
    exact h.addresses _ hr
  · have hn : us.length ∉ rs.map (fun r => r.1.val) := by
      intro hm
      obtain ⟨r, hr, he⟩ := List.mem_map.mp hm
      exact Nat.ne_of_lt (h.bound r hr) he
    simp [accepted, List.zipIdx_append, hn]

theorem Requests.defer {a i p us rs} (h : Requests a i p us rs) {x : UEntry} {j : Usize} {req}
    (hj : j.val = us.length) (hw : Waiting a i p x.2.1.nibbles x.1 req) :
    Requests a i p (us ++ [x]) (rs ++ [(j, req)]) ∧
      accepted (us ++ [x]) (rs ++ [(j, req)]) = accepted us rs := by
  refine ⟨⟨?_, ?_⟩, ?_⟩
  · refine List.pairwise_append.mpr ⟨h.ordered, by simp, ?_⟩
    intro r hr s hs
    rw [List.mem_singleton] at hs; subst s
    exact hj ▸ h.bound _ hr
  · intro r hr
    rcases List.mem_append.mp hr with hr | hr
    · exact (h.commit x).1.addresses _ hr
    · rw [List.mem_singleton] at hr; subst r
      exact ⟨x, by simp [hj], hw⟩
  · let f := fun (xs : List Ticket) (y : UEntry × Nat) => decide (y.2 ∉ xs.map (fun r => r.1.val))
    have he : us.zipIdx.filter (f (rs ++ [(j, req)])) = us.zipIdx.filter (f rs) := by
      refine List.filter_congr ?_
      rintro ⟨y, n⟩ hy
      have hn : n < us.length := by simpa using (List.mem_zipIdx hy).2.1
      simp [f, hj, Nat.ne_of_lt hn]
    unfold accepted
    rw [List.zipIdx_append, List.filter_append, he]
    simp [f, hj]

theorem Requests.none {a i p us rs} (h : Requests a i p us rs)
    (hr : ∀ P key req, ¬ Waiting a i p P key req) : rs = [] := by
  by_contra hn
  obtain ⟨r, hm⟩ := List.exists_mem_of_ne_nil _ hn
  obtain ⟨x, -, hw⟩ := h.addresses r hm
  exact hr _ _ _ hw

end reth_trie_sparse.spec
