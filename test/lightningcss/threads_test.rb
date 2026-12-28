# frozen_string_literal: true

require "test_helper"

module LightningCSS
  class ThreadsTest < Minitest::Spec
    STYLESHEET = (1..50_000).map { |i| ".c#{i} { color: #ff0000; padding: #{i % 40}px }" }.join("\n")

    test "lets another thread run while the native library works" do
      ticks = 0
      running = true

      worker = Thread.new { ticks += 1 while running }

      sleep 0.05

      before = ticks
      LightningCSS.transform(STYLESHEET, minify: true)
      during = ticks - before

      running = false
      worker.join

      assert_operator during, :>, 0
    end

    test "keeps reading the source it was given while another thread changes it" do
      expected = LightningCSS.transform(STYLESHEET, minify: true).code
      source = +"" << STYLESHEET

      started = Queue.new

      changer = Thread.new do
        started.pop
        (source.bytesize - 1).step(0, -4096) { |offset| source.setbyte(offset, "@".ord) }
      end

      started << true
      actual = LightningCSS.transform(source, minify: true).code
      changer.join

      assert_equal expected, actual
    end
  end
end
