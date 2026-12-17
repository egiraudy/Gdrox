// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import GdroxIPC
import SwiftUI

/// One "needs you" line with a button to the view that resolves it.
struct AttentionRow: View {
    let item: AttentionItem
    let showProfile: Bool
    let l10n: GdroxL10n
    let onReview: () -> Void

    var body: some View {
        let message = l10n.attentionMessage(for: item)
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.red)
            Text(showProfile ? "\(item.profileID): \(message)" : message)
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            Button(l10n.string(item.kind == .authRevoked ? "attention.button.sign_in" : "attention.button.review"), action: onReview)
                .controlSize(.small)
        }
    }
}
